//! Uses the window as a person does, without a screen and with a made-up session.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use egui::accesskit::{Action, ActionRequest, Live, Node, TreeId, TreeUpdate};
use egui::{Key, Modifiers, PointerButton, Pos2, Rect};

use super::app::App;
use super::folders::Folders;
use super::person::{Answer, Ask, Message, What};
use super::view::{Input, Size, View};
use crate::desk::{Command, Overview, Reply};
use crate::device::Protection;
use crate::model::{About, Address, ItemId, Login, Matching, Previous, Summary};
use crate::presence::Method;
use crate::secret::SecretString;
use crate::session::{Choice, Question, TIME_TO_READ};
use crate::sites::{Name, Shown};
use crate::transfer::import_csv;

type Sent = Rc<RefCell<VecDeque<(Command, SyncSender<Reply>)>>>;

/// The window, and everything around it.
pub struct Stage {
    pub view: View,
    pub now: Instant,
    pub size: [u32; 2],
    /// What the session says about the vault.
    pub overview: Rc<RefCell<Overview>>,
    sent: Sent,
    /// What a screen reader knows.
    tree: Option<TreeUpdate>,
    pub folder: tempfile::TempDir,
}

pub fn overview(items: Option<Vec<Summary>>) -> Overview {
    Overview {
        exists: true,
        items,
        method: Some(Method::WindowsHello),
        method_needs_password: false,
        protection: Some(Protection::Chip),
        keys_may_be_swapped: false,
        restore_not_confirmed: false,
        backups: Vec::new(),
    }
}

fn same(overview: &Overview) -> Overview {
    Overview {
        items: overview.items.clone(),
        backups: overview.backups.clone(),
        ..*overview
    }
}

pub fn login(name: &str, username: &str) -> (Summary, Login) {
    let login = Login {
        name: name.into(),
        username: username.into(),
        addresses: vec![Address {
            url: format!("https://{name}/login"),
            matching: Matching::WholeSite,
        }],
        password: "made-up Pa55word!".into(),
        ..Login::default()
    };
    let summary = Summary {
        id: ItemId::random(),
        about: About::Login {
            name: login.name.clone(),
            username: login.username.clone(),
            addresses: login.addresses.clone(),
            approved_sites: Vec::new(),
        },
        changed: 1_790_000_000,
    };
    (summary, login)
}

impl Stage {
    pub fn new(overview: Overview) -> Self {
        let folder = tempfile::tempdir().unwrap();
        for name in ["Downloads", "Desktop"] {
            std::fs::create_dir(folder.path().join(name)).unwrap();
        }
        let overview = Rc::new(RefCell::new(overview));
        let sent = Sent::default();
        let (own_overview, own_sent) = (overview.clone(), sent.clone());
        let send = move |command| {
            let (sender, reply) = sync_channel(1);
            if matches!(command, Command::Look) {
                let overview = Box::new(same(&own_overview.borrow()));
                sender.send(Reply::Overview(overview)).unwrap();
            } else {
                own_sent.borrow_mut().push_back((command, sender));
            }
            reply
        };
        let now = Instant::now();
        let app = App::new(Box::new(send), Folders::in_test(folder.path()), now);
        let mut stage = Self {
            view: View::new(app, now),
            now,
            size: [980, 700],
            overview,
            sent,
            tree: None,
            folder,
        };
        stage.view.set_still(false, now);
        stage.view.resize(stage.size, 1.0, now);
        stage.view.focus(true, now);
        stage
    }

    /// With the main window open, and long enough for buttons to count.
    pub fn opened(overview: Overview) -> Self {
        let mut stage = Self::new(overview);
        stage.hear(Message::Show);
        stage.pass(ABOVE_TIME_TO_READ);
        stage
    }

    pub fn hear(&mut self, message: Message) {
        assert!(self.view.hear(message, self.now));
        self.look();
    }

    /// Time goes by, and the window is drawn whenever that's needed.
    pub fn pass(&mut self, milliseconds: u64) {
        for _ in 0..milliseconds.div_ceil(20) {
            self.now += Duration::from_millis(20);
            self.view.wake(self.now);
            self.look();
        }
    }

    fn look(&mut self) {
        // As the system's side does it: nothing is painted if nothing has changed.
        if std::mem::take(&mut self.view.is_changed) {
            self.view.painted(self.now);
        }
        if let Some(tree) = self.view.access.take() {
            self.tree = Some(tree);
        }
    }

    fn resize(&mut self, size: [u32; 2]) {
        self.size = size;
        self.view.resize(size, 1.0, self.now);
        self.look();
    }

    pub fn focus(&mut self, is_focused: bool) {
        self.view.focus(is_focused, self.now);
        self.look();
    }

    pub fn input(&mut self, input: Input<'_>) {
        self.view.input(input, self.now);
        self.look();
    }

    pub fn key(&mut self, key: Key, is_pressed: bool) {
        self.input(Input::Key {
            which: key as u32,
            key: Some(key),
            text: None,
            is_pressed,
            is_repeated: false,
        });
    }

    pub fn hit(&mut self, key: Key) {
        self.key(key, true);
        self.key(key, false);
    }

    /// Letter by letter.
    pub fn write(&mut self, text: &str) {
        for letter in text.chars() {
            let mut bytes = [0; 4];
            for is_pressed in [true, false] {
                self.input(Input::Key {
                    which: letter as u32 | 0x100_0000,
                    key: Key::from_name(letter.encode_utf8(&mut bytes)),
                    text: is_pressed.then_some(letter.encode_utf8(&mut bytes)),
                    is_pressed,
                    is_repeated: false,
                });
            }
        }
    }

    fn find(&self, name: &str) -> Option<(egui::accesskit::NodeId, &Node)> {
        let nodes = &self.tree.as_ref()?.nodes;
        let fits = |node: &&(_, Node)| node.1.label() == Some(name) || node.1.value() == Some(name);
        // The label above a field has the same name.
        let is_label = |node: &&(_, Node)| node.1.role() == egui::accesskit::Role::Label;
        (nodes.iter().filter(fits).min_by_key(is_label)).map(|(id, node)| (*id, node))
    }

    pub fn shows(&self, text: &str) -> bool {
        let nodes = self.tree.iter().flat_map(|tree| &tree.nodes);
        (nodes
            .flat_map(|(_, node)| [node.label(), node.value()])
            .flatten())
        .any(|own| own.contains(text))
    }

    fn place(&self, name: &str) -> Rect {
        let (_, node) = self.find(name).unwrap_or_else(|| panic!("no {name}"));
        let bounds = node.bounds().unwrap();
        Rect::from_min_max(
            Pos2::new(bounds.x0 as f32, bounds.y0 as f32),
            Pos2::new(bounds.x1 as f32, bounds.y1 as f32),
        )
    }

    pub fn point_at(&mut self, name: &str) {
        self.input(Input::PointerMoved(self.place(name).center()));
    }

    fn scroll_down(&mut self) {
        for _ in 0..20 {
            self.input(Input::Wheel(egui::vec2(0.0, -100.0)));
            self.pass(40);
        }
    }

    /// What has the keyboard.
    fn focused(&self) -> &Node {
        let tree = self.tree.as_ref().unwrap();
        let node = tree.nodes.iter().find(|(id, _)| *id == tree.focus);
        &node.expect("nothing has it").1
    }

    pub fn button(&mut self, is_pressed: bool) {
        let button = PointerButton::Primary;
        self.input(Input::Button { button, is_pressed });
    }

    pub fn click(&mut self, name: &str) {
        self.point_at(name);
        self.button(true);
        self.button(false);
    }

    /// As a screen reader does it, which also reaches what would have to be scrolled to.
    pub fn activate(&mut self, name: &str) {
        self.act(name, Action::Click);
    }

    pub fn act(&mut self, name: &str, action: Action) {
        let (id, _) = self.find(name).unwrap_or_else(|| panic!("no {name}"));
        self.input(Input::Access(ActionRequest {
            action,
            target_tree: TreeId::ROOT,
            target_node: id,
            data: None,
        }));
    }

    /// The next command, which the person has just caused.
    pub fn command(&self) -> (Command, SyncSender<Reply>) {
        self.sent.borrow_mut().pop_front().expect("a command")
    }

    pub fn has_command(&self) -> bool {
        !self.sent.borrow().is_empty()
    }

    pub fn reply(&mut self, reply: Reply) -> Command {
        let (command, sender) = self.command();
        sender.send(reply).ok().unwrap();
        self.pass(60);
        command
    }

    pub fn ask(&mut self, what: What) -> Receiver<Answer> {
        let (answer, answers) = sync_channel(1);
        self.hear(Message::Ask(Ask { what, answer }));
        answers
    }

    pub fn pixels(&mut self) -> Vec<u32> {
        let mut pixels = vec![0; (self.size[0] * self.size[1]) as usize];
        self.view.draw(&mut pixels);
        pixels
    }
}

pub fn shown(text: &str) -> Shown {
    Shown {
        text: text.into(),
        warning: None,
    }
}

fn sign_in() -> What {
    What::Agree(Question::SignWithPasskey {
        page: shown("example.com"),
        user_name: Name::new("someone"),
    })
}

fn unlock() -> What {
    What::Password {
        question: Question::UnlockByPerson,
        was_wrong: false,
    }
}

pub const ABOVE_TIME_TO_READ: u64 = TIME_TO_READ.as_millis() as u64 + 60;

#[test]
fn a_click_counts_only_after_the_time_to_read() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    stage.click("Sign in");
    stage.activate("Sign in");
    stage.pass(400);
    stage.click("Sign in");
    // Begins too early, and ends in time.
    stage.button(true);
    stage.pass(200);
    stage.button(false);
    assert!(answers.try_recv().is_err());
    assert!(stage.view.has_question());
    stage.click("Sign in");
    assert!(matches!(answers.try_recv(), Ok(Answer::Yes)));
}

#[test]
fn a_click_that_waited_while_the_program_stood_still_answers_nothing() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    stage.pass(100);
    // The system brings what waited first, and then the program looks at the clock.
    stage.now += Duration::from_secs(3);
    stage.click("Sign in");
    assert!(answers.try_recv().is_err());
    // It may also have stood still right before that look, with more still on its way.
    stage.view.wake(stage.now);
    stage.look();
    stage.click("Sign in");
    assert!(answers.try_recv().is_err());
    assert!(stage.view.has_question());
    stage.pass(40);
    stage.click("Sign in");
    assert!(matches!(answers.try_recv(), Ok(Answer::Yes)));

    let mut stage = Stage::new(overview(None));
    stage.hear(Message::Show);
    stage.pass(100);
    stage.now += Duration::from_secs(3);
    stage.click("Unlock");
    assert!(!stage.has_command());
    stage.pass(40);
    stage.click("Unlock");
    assert!(stage.has_command());
}

#[test]
fn what_is_behind_two_questions_in_a_row_stays_dark() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    let bright = stage.pixels()[0];
    let _first = stage.ask(sign_in());
    stage.pass(400);
    let dark = stage.pixels()[0];
    assert_ne!(dark, bright);
    let _second = stage.ask(sign_in());
    assert_eq!(stage.pixels()[0], dark);
}

#[test]
fn nothing_moves_until_the_system_allows_it() {
    let mut stage = Stage::new(overview(None));
    let now = stage.now;
    let folders = Folders::in_test(stage.folder.path());
    let send = |_| sync_channel(1).1;
    stage.view = View::new(App::new(Box::new(send), folders, now), now);
    stage.view.resize(stage.size, 1.0, now);
    stage.view.focus(true, now);
    stage.hear(Message::Show);
    let bright = stage.pixels()[0];
    let _answers = stage.ask(sign_in());
    let first = stage.pixels();
    assert_ne!(first[0], bright);
    stage.pass(400);
    assert!(stage.pixels() == first);
    // The yes button changes once, when it begins to work.
    stage.pass(200);
    let last = stage.pixels();
    assert!(last != first);
    stage.pass(600);
    assert!(stage.pixels() == last);
}

#[test]
fn the_yes_button_fills_whatever_the_mouse_does() {
    let picture = |moves_after: Option<u64>| {
        let mut stage = Stage::new(overview(None));
        let _answers = stage.ask(sign_in());
        if let Some(microseconds) = moves_after {
            stage.now += Duration::from_micros(microseconds);
            stage.input(Input::PointerMoved(Pos2::new(3.0, 3.0)));
        }
        stage.pass(ABOVE_TIME_TO_READ + 100);
        stage.pixels()
    };
    let calm = picture(None);
    for microseconds in [30, 100, 1_000] {
        assert!(picture(Some(microseconds)) == calm);
    }
}

/// What is to the right of the list.
fn right_side(stage: &mut Stage) -> Vec<u32> {
    let width = stage.size[0] as usize;
    let rows = stage.pixels();
    rows.chunks(width)
        .flat_map(|row| &row[310..])
        .copied()
        .collect()
}

fn with_password_shown(password: &str) -> Stage {
    let (first, _) = login("alpha.example", "someone");
    let (summary, mut login) = login("shop.example", "someone");
    login.password = password.into();
    let mut stage = Stage::opened(overview(Some(vec![first, summary])));
    stage.activate("shop.example, someone");
    stage.pass(600);
    stage.activate("Show: Password");
    stage.reply(Reply::Login(Box::new(login)));
    stage.pass(700);
    stage
}

#[test]
fn a_shown_password_vanishes_at_once_behind_a_question() {
    let picture = |password: &str| {
        let mut stage = with_password_shown(password);
        let _answers = stage.ask(sign_in());
        stage.pass(ABOVE_TIME_TO_READ);
        let before = stage.pixels();
        stage.focus(false);
        (before, stage.pixels())
    };
    let ((one, one_later), (other, other_later)) = (picture("iiii"), picture("WWWWWWWW"));
    assert!(one != other);
    assert!(one_later == other_later);
}

#[test]
fn different_passwords_never_look_the_same() {
    let in_the_list = |password: &str| right_side(&mut with_password_shown(password));
    let in_a_field = |password: &str| {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.activate("Show: Password");
        stage.act("Password", Action::Focus);
        stage.write(password);
        stage.pass(300);
        right_side(&mut stage)
    };
    let pairs = [
        // Our fonts have neither, both, or have to show nothing.
        ("\u{5f20}", "\u{4f1f}"),
        ("a\u{430}", "aa"),
        ("a b", "a\u{a0}b"),
        ("a\u{200b}b", "a\u{2060}b"),
        ("\u{5f20}", "[U+5F20]"),
        ("a", "a "),
        ("a", " a"),
        ("\u{e4}", "\u{4d3}"),
        ("-\u{2010}", "-\u{2011}"),
    ];
    for (one, other) in pairs {
        assert!(in_the_list(one) != in_the_list(other), "{one:?} {other:?}");
        assert!(in_a_field(one) != in_a_field(other), "{one:?} {other:?}");
    }
    // A field takes no line breaks. One of these is where the line ends anyway.
    for count in 30..45 {
        let start = "a".repeat(count);
        let (one, other) = (format!("{start}b"), format!("{start}\nb"));
        assert!(in_the_list(&one) != in_the_list(&other), "{count}");
    }
}

#[test]
fn text_fields_say_which_letters_they_cannot_draw() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.act("User name", Action::Focus);
    stage.write("a");
    assert!(!stage.shows("U+"));
    stage.write("\u{5f20}");
    assert!(stage.shows("a[U+5F20]"));
}

/// Types a password for a new login, with something else in between, and saves it.
fn saved_password(mut between: impl FnMut(&mut Stage)) -> String {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.act("Name", Action::Focus);
    stage.write("My shop");
    stage.act("Password", Action::Focus);
    for letter in "made-up 1234".chars() {
        stage.write(&letter.to_string());
        between(&mut stage);
        stage.pass(100);
    }
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Save");
    let (Command::Save { login, .. }, _) = stage.command() else {
        panic!("another command");
    };
    login.password.reveal().into()
}

#[test]
fn asking_for_the_window_again_and_again_takes_no_letters() {
    let asked = saved_password(|stage| stage.hear(Message::Show));
    assert_eq!(asked, "made-up 1234");
    // It does come to the front if it isn't there.
    let mut stage = Stage::opened(overview(None));
    stage.focus(false);
    stage.view.wants_front = false;
    stage.hear(Message::Show);
    assert!(stage.view.wants_front);
}

const MISSING: &str = "Some of what you typed or pasted is missing";

#[test]
fn a_password_field_says_when_letters_are_missing() {
    let news = || Message::Backups(Err(crate::Error::Refused("full")));
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.act("Password", Action::Focus);
    stage.write("a");
    stage.hear(news());
    assert!(!stage.shows(MISSING));
    stage.write("b");
    assert!(stage.shows(MISSING));
    // More letters don't bring back the one that is missing.
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("c");
    assert!(stage.shows(MISSING));
    stage.hit(Key::Backspace);
    assert!(stage.shows(MISSING));
    stage.hit(Key::Backspace);
    assert!(!stage.shows(MISSING));
    // It's the same if a question comes up while the person is typing.
    stage.write("a");
    let _answers = stage.ask(sign_in());
    stage.write("b");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("No");
    assert!(stage.shows(MISSING));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hit(Key::Backspace);
    assert!(!stage.shows(MISSING));
    // Another question may follow before that one is closed.
    stage.write("a");
    let _answers = stage.ask(sign_in());
    stage.write("b");
    let _answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("c");
    stage.click("Cancel");
    assert!(stage.shows(MISSING));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hit(Key::Backspace);
    // What a question has taken says nothing about the field behind it.
    let _answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("a");
    stage.click("Cancel");
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(!stage.shows(MISSING));
}

#[test]
fn a_paste_goes_only_where_the_person_wanted_it() {
    // As the system's side does it.
    let ask = |stage: &mut Stage| {
        let modifiers = Modifiers::COMMAND | Modifiers::CTRL;
        stage.input(Input::Modifiers(modifiers));
        stage.key(Key::V, true);
        let wants = stage.view.wants_paste(Key::V as u32, Some(Key::V));
        stage.key(Key::V, false);
        stage.input(Input::Modifiers(Modifiers::default()));
        wants
    };
    let pasted = |number, text: &str| Message::Pasted(number, Some(text.into()));
    let mut stage = Stage::new(overview(Some(Vec::new())));
    stage.hear(Message::Show);
    assert!(ask(&mut stage).is_none());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("New login");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.act("User name", Action::Focus);
    let number = ask(&mut stage).unwrap();
    // Another program can take its time.
    stage.pass(3_000);
    stage.hear(pasted(number, "someone"));
    assert!(stage.shows("someone"));
    // The person has gone on, and the field that they are in now has everything.
    let number = ask(&mut stage).unwrap();
    stage.act("Password", Action::Focus);
    stage.write("a");
    stage.hear(pasted(number, "late"));
    assert!(!stage.shows("late"));
    assert!(!stage.shows(MISSING));
    // Here it's the field with the password that gets nothing, and says so at once.
    let old = ask(&mut stage).unwrap();
    stage.act("User name", Action::Focus);
    assert!(stage.shows(MISSING));
    // An old one doesn't come instead of the one that was asked for last.
    let number = ask(&mut stage).unwrap();
    stage.hear(pasted(old, "secret"));
    assert!(!stage.shows("secret"));
    stage.hear(Message::Pasted(old, None));
    stage.hear(pasted(number, " else"));
    assert!(stage.shows("someone else"));
    // Another window has come to the front.
    stage.act("Password", Action::Focus);
    stage.hit(Key::Backspace);
    assert!(!stage.shows(MISSING));
    ask(&mut stage).unwrap();
    stage.focus(false);
    stage.focus(true);
    assert!(stage.shows(MISSING));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("a");
    stage.hit(Key::Backspace);
    assert!(!stage.shows(MISSING));
    // A question has come.
    let number = ask(&mut stage).unwrap();
    let answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hear(pasted(number, "late"));
    stage.write("x");
    stage.hit(Key::Enter);
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("no password");
    };
    assert_eq!(password.reveal(), "x");
    assert!(stage.shows(MISSING));
}

#[test]
fn what_was_behind_a_checked_password_can_be_read_first() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("made up");
    stage.hit(Key::Enter);
    assert!(answers.try_recv().is_ok());
    stage.hear(Message::Show);
    while !stage.shows("Your vault is locked") {
        stage.pass(20);
    }
    stage.click("Unlock");
    assert!(!stage.has_command());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Unlock");
    assert!(stage.has_command());
}

#[test]
fn what_was_chosen_stays_calm_when_only_the_list_changes() {
    let mut stage = with_password_shown("made-up");
    stage.activate("Edit");
    stage.click("Search");
    stage.pass(600);
    let calm = right_side(&mut stage);
    let (new, _) = login("aaa.example", "someone");
    (stage.overview.borrow_mut().items.as_mut().unwrap()).insert(0, new);
    for _ in 0..70 {
        stage.pass(100);
        assert!(right_side(&mut stage) == calm);
    }
    assert!(stage.shows("aaa.example, someone"));
    // Hides it in the list, and brings it back in another row.
    stage.write("a");
    stage.write("a");
    assert!(right_side(&mut stage) == calm);
    stage.hit(Key::Backspace);
    stage.hit(Key::Backspace);
    stage.pass(100);
    assert!(right_side(&mut stage) == calm);
}

#[test]
fn nothing_is_drawn_while_a_question_waits() {
    let mut stage = Stage::opened(overview(None));
    // The vault works on this until the question is answered.
    stage.click("Unlock");
    stage.pass(400);
    let _answers = stage.ask(unlock());
    stage.pass(1_000);
    for _ in 0..100 {
        stage.now += Duration::from_millis(20);
        stage.view.wake(stage.now);
        assert!(!stage.view.is_changed);
    }
}

#[test]
fn keys_count_only_after_the_time_to_read() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    stage.pass(400);
    stage.key(Key::Escape, true);
    stage.pass(ABOVE_TIME_TO_READ);
    // Still held down, so the keyboard sends it again and again.
    stage.input(Input::Key {
        which: Key::Escape as u32,
        key: Some(Key::Escape),
        text: None,
        is_pressed: true,
        is_repeated: true,
    });
    stage.key(Key::Escape, false);
    // No button is chosen in advance.
    stage.hit(Key::Enter);
    stage.hit(Key::Space);
    assert!(stage.view.has_question());
    tab_and_enter(&mut stage, 2);
    assert!(matches!(answers.try_recv(), Ok(Answer::Yes)));
}

#[test]
fn a_question_waits_until_the_person_stops_typing() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    let write = |stage: &mut Stage, text: &str| {
        for letter in text.chars() {
            stage.write(&letter.to_string());
            stage.pass(120);
        }
    };
    // Into a web page, without a look at the screen.
    for _ in 0..2 {
        write(&mut stage, "someone");
        for key in [Key::Tab, Key::Tab, Key::Enter] {
            stage.hit(key);
            stage.pass(120);
        }
    }
    write(&mut stage, "someone");
    stage.click("Sign in");
    assert!(answers.try_recv().is_err() && stage.view.has_question());
    stage.pass(ABOVE_TIME_TO_READ);
    // Shift alone means nothing yet.
    stage.input(Input::Key {
        which: 1,
        key: None,
        text: None,
        is_pressed: true,
        is_repeated: false,
    });
    stage.click("Sign in");
    assert!(matches!(answers.try_recv(), Ok(Answer::Yes)));
}

#[test]
fn the_master_password_can_be_typed_without_a_pause() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    // The first letters come too early.
    for letter in "12345678".chars() {
        stage.write(&letter.to_string());
        stage.pass(120);
    }
    stage.hit(Key::Tab);
    stage.hit(Key::Enter);
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("no password");
    };
    assert_eq!(password.reveal(), "678");
}

/// Uses the Tab key this often, and then Enter.
fn tab_and_enter(stage: &mut Stage, count: usize) {
    for _ in 0..count {
        stage.hit(Key::Tab);
    }
    stage.hit(Key::Enter);
}

#[test]
fn the_tab_key_comes_to_the_no_first() {
    let choose = || What::Choose {
        page: shown("example.com"),
        choices: ["one", "two"]
            .map(|name| Choice {
                user_name: Name::new(name),
                replaced: false,
            })
            .into(),
    };
    let unseal = || What::Unseal {
        question: Question::UnlockByPerson,
        method: Method::WindowsHello,
        was_closed: false,
    };
    let answer = |what: What, count: usize| {
        let mut stage = Stage::new(overview(None));
        let answers = stage.ask(what);
        stage.pass(ABOVE_TIME_TO_READ);
        tab_and_enter(&mut stage, count);
        answers.try_recv().unwrap()
    };
    for what in [sign_in(), choose(), unseal()] {
        assert!(matches!(answer(what, 1), Answer::No));
    }
    // And then to everything else.
    assert!(matches!(answer(sign_in(), 2), Answer::Yes));
    assert!(matches!(answer(sign_in(), 3), Answer::No));
    assert!(matches!(answer(choose(), 2), Answer::Choice(0)));
    assert!(matches!(answer(choose(), 3), Answer::Choice(1)));
    assert!(matches!(answer(choose(), 4), Answer::No));
    assert!(matches!(answer(unseal(), 2), Answer::UseMethod(_)));
    assert!(matches!(answer(unseal(), 3), Answer::UsePassword));
}

#[test]
fn the_tab_key_comes_to_the_no_first_in_the_main_window() {
    let mut stage = importing();
    tab_and_enter(&mut stage, 1);
    assert!(stage.shows("Question 2 of 3"));
    for _ in 0..2 {
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("No, leave it out");
    }
    let Command::StoreCsv(import) = stage.reply(Reply::CsvStored(1)) else {
        panic!("nothing to store");
    };
    assert!(import.other_sites.iter().all(|other| !other.confirmed));
    stage.pass(ABOVE_TIME_TO_READ);
    tab_and_enter(&mut stage, 1);
    assert!(!stage.has_command());

    let (summary, _) = login("example.com", "someone");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Delete…");
    stage.pass(ABOVE_TIME_TO_READ);
    tab_and_enter(&mut stage, 1);
    assert!(!stage.shows("Keep it") && !stage.has_command());
}

#[test]
fn a_key_that_was_down_before_the_window_came_doesnt_count() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    stage.input(Input::Held(Key::Escape as u32));
    stage.pass(660);
    // The system doesn't say that this one is repeated.
    stage.key(Key::Escape, true);
    stage.key(Key::Escape, false);
    assert!(stage.view.has_question());
    stage.hit(Key::Escape);
    assert!(matches!(answers.try_recv(), Ok(Answer::No)));

    // Nobody hears that it's released while another window is in front.
    let answers = stage.ask(sign_in());
    stage.input(Input::Held(Key::Escape as u32));
    stage.focus(false);
    stage.focus(true);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hit(Key::Escape);
    assert!(matches!(answers.try_recv(), Ok(Answer::No)));
}

#[test]
fn a_window_that_comes_to_the_front_again_still_takes_keys() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.act("Search", Action::Focus);
    stage.pass(1000);
    stage.hear(Message::Show);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("found");
    assert!(stage.shows("found"));
}

#[test]
fn a_question_after_one_that_ran_out_says_so_first() {
    let mut stage = Stage::new(overview(None));
    let first = stage.ask(sign_in());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hear(Message::Close);
    assert!(first.recv().is_err());
    let second = stage.ask(sign_in());
    // Meant for the first one.
    stage.pass(700);
    assert!(!stage.shows("Sign in"));
    tab_and_enter(&mut stage, 1);
    assert!(stage.shows("Sign in") && second.try_recv().is_err());
    stage.click("Sign in");
    stage.hit(Key::Enter);
    assert!(second.try_recv().is_err() && stage.view.has_question());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Sign in");
    assert!(matches!(second.try_recv(), Ok(Answer::Yes)));

    // Not after an answer, and not once the person knows.
    stage.ask(sign_in());
    assert!(stage.shows("Sign in"));
    stage.hear(Message::Close);
    stage.pass(10_000);
    stage.click("Close");
    assert_eq!(stage.view.size(), Some(Size::Small));
    stage.ask(sign_in());
    assert!(stage.shows("Sign in"));
}

#[test]
fn what_is_typed_when_a_question_runs_out_goes_nowhere() {
    for is_open in [false, true] {
        let mut stage = if is_open {
            Stage::opened(overview(Some(Vec::new())))
        } else {
            Stage::new(overview(None))
        };
        if is_open {
            stage.act("Search", Action::Focus);
        }
        let answers = stage.ask(unlock());
        stage.pass(ABOVE_TIME_TO_READ);
        stage.write("hun");
        stage.hear(Message::Close);
        for letter in ["t", "e", "r", "2"] {
            stage.pass(ABOVE_TIME_TO_READ);
            stage.write(letter);
        }
        stage.hit(Key::Enter);
        stage.hear(Message::Close);
        stage.hear(Message::Show);
        stage.pass(60_000);
        stage.hit(Key::Enter);
        assert!(stage.shows("The question has run out") && !stage.shows("ter2"));
        // It goes past egui, as in the field for the password.
        assert!(stage.view.wants_secret());
        assert!(answers.try_recv().is_err());
        stage.click("Close");
        stage.pass(1000);
        // The browser has asked for the main window meanwhile.
        assert_eq!(stage.view.size(), Some(Size::Full));
        assert!(!stage.shows("ter2") && !stage.shows("The question has run out"));
    }
    // The system's own button closes it, too.
    let mut stage = Stage::new(overview(None));
    stage.ask(unlock());
    stage.hear(Message::Close);
    stage.view.close_button(stage.now);
    assert_eq!(stage.view.size(), None);
}

#[test]
fn the_time_starts_again_when_the_window_comes_back() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.focus(false);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Sign in");
    stage.focus(true);
    stage.click("Sign in");
    assert!(answers.try_recv().is_err());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Sign in");
    assert!(matches!(answers.try_recv(), Ok(Answer::Yes)));
}

#[test]
fn a_click_for_one_question_never_answers_the_next() {
    let mut stage = Stage::new(overview(None));
    let first = stage.ask(sign_in());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.point_at("Sign in");
    stage.button(true);
    let second = stage.ask(sign_in());
    stage.button(false);
    stage.click("Sign in");
    assert!(first.try_recv().is_err() && second.try_recv().is_err());
}

#[test]
fn a_question_gives_the_screen_back() {
    let (summary, _) = login("example.com", "someone");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("New login");
    stage.act("User name", Action::Focus);
    stage.write("a new user");
    let before = stage.pixels();

    let answers = stage.ask(sign_in());
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.pixels() != before);
    assert!(!stage.shows("New login"));
    // Goes to the question, and nothing goes to what is below it.
    stage.write("x");
    stage.hit(Key::Backspace);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("No");
    assert!(matches!(answers.try_recv(), Ok(Answer::No)));
    // Meant for the question, which has just gone.
    stage.write("y");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.view.input(Input::PointerGone, stage.now);
    let after = stage.pixels();
    assert!(after == before);
    stage.write("!");
    assert!(stage.shows("a new user!"));
}

#[test]
fn the_session_can_close_a_question() {
    let mut stage = Stage::new(overview(None));
    assert_eq!(stage.view.size(), None);
    let answers = stage.ask(sign_in());
    assert_eq!(stage.view.size(), Some(Size::Small));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hear(Message::Close);
    assert!(answers.recv().is_err());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Close");
    // For another question that may come at once.
    assert_eq!(stage.view.size(), Some(Size::Small));
    stage.pass(400);
    assert_eq!(stage.view.size(), None);

    // While Windows Hello was asking, nobody typed anything here.
    let answers = stage.ask(What::Unseal {
        question: Question::UnlockByPerson,
        method: Method::WindowsHello,
        was_closed: false,
    });
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Use Windows Hello");
    assert!(matches!(answers.try_recv(), Ok(Answer::UseMethod(_))));
    stage.hear(Message::Close);
    stage.pass(400);
    assert_eq!(stage.view.size(), None);
}

#[test]
fn closing_the_window_is_a_no() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    stage.view.close_button(stage.now);
    assert!(answers.recv().is_err());
    assert_eq!(stage.view.size(), None);
}

#[test]
fn asks_for_the_master_password() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    stage.write("too early");
    stage.pass(ABOVE_TIME_TO_READ);
    // Nothing has been typed yet.
    stage.hit(Key::Enter);
    stage.write("five words are not enoughh");
    stage.hit(Key::Backspace);
    stage.input(Input::Composed(" é"));
    stage.hit(Key::Enter);
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("no password");
    };
    assert_eq!(password.reveal(), "five words are not enough é");
    // The answer takes a while.
    assert!(stage.shows("Checking your password…"));
}

#[test]
fn text_of_an_input_method_that_began_too_early_is_left_out() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    stage.input(Input::Composing("n"));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("你"));
    stage.input(Input::Composing("h"));
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("好"));
    stage.hit(Key::Enter);
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("no password");
    };
    assert_eq!(password.reveal(), "好");
}

#[test]
fn news_stays_until_it_is_closed() {
    let mut stage = Stage::new(overview(None));
    let error = || Err(crate::Error::Refused("the disk is full"));
    stage.hear(Message::Backups(error()));
    stage.pass(60_000);
    assert_eq!(stage.view.size(), Some(Size::Small));
    assert!(stage.shows("The disk is full."));
    stage.activate("Close this message");
    assert_eq!(stage.view.size(), None);
    // The same thing isn't said each time.
    stage.hear(Message::Backups(error()));
    assert_eq!(stage.view.size(), None);
}

#[test]
fn files_that_need_a_decision_are_named() {
    let mut stage = Stage::new(overview(None));
    let one = |name: &str| vec![std::path::Path::new("/somewhere").join(name)];
    stage.hear(Message::Backups(Ok(crate::setup::Notices {
        no_new_backup: Some(crate::Error::Refused("full")),
        foreign: one("phone"),
        foreign_of_earlier_codes: one("older"),
        unreadable: one("notes.txt"),
        with_more: vec![crate::backup::Backup {
            path: "/somewhere/newer".into(),
            made: 0,
            number: 0,
            is_renamed: false,
            salt: [0; 32],
            line: [0; 16],
        }],
        unfinished_exports: one("passwords.csv"),
        ..Default::default()
    })));
    for text in [
        "There is no new backup of your vault.",
        "fit your recovery code, but don't seem to be from this vault: phone.",
        "an older recovery code of yours, but don't seem to be from this vault: older.",
        "can't be read, so nobody can tell whether an older recovery code opens them: notes.txt.",
        "these other backups have something that is missing in it: newer (made on",
        "passwords.csv in the folder /somewhere.",
    ] {
        assert!(stage.shows(text), "{text}");
    }

    let (summary, _) = login("example.com", "someone");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Delete…");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Delete");
    stage.reply(Reply::InForeignBackups(one("phone")));
    assert!(stage.shows("It isn't deleted yet.") && stage.shows("another vault: phone."));
}

#[test]
fn logins_that_would_be_lost_with_another_are_named_first() {
    let (summary, _) = login("example.com", "someone");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Delete…");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Also remove it from all backups");
    stage.activate("Delete");
    let lost = ["old bank", "old shop"].map(|name| login(name, "sam").0.about);
    let is_first = |command: &Command| {
        matches!(command, Command::Delete { also_from_backups, although_last_copies, .. }
            if *also_from_backups && !although_last_copies)
    };
    assert!(is_first(&stage.reply(Reply::LastCopies(lost.into()))));
    assert!(stage.shows("old bank, sam") && stage.shows("old shop, sam"));
    // Not with a double click on the button that was there before.
    stage.activate("Delete all of them");
    assert!(!stage.has_command());
    // Only while those backups would go.
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Also remove it from all backups");
    assert!(!stage.shows("old bank, sam"));
    stage.activate("Also remove it from all backups");
    assert!(stage.shows("old bank, sam"));
    stage.activate("Delete all of them");
    let command = stage.reply(Reply::Done);
    let knows = |command: &Command| matches!(command, Command::Delete { although_last_copies, .. } if *although_last_copies);
    assert!(knows(&command) && stage.shows("Deleted."));
}

#[test]
fn a_window_that_nobody_uses_has_almost_nothing_to_do() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.pass(6000);
    stage.view.is_changed = false;
    let mut wakes = 0;
    let end = stage.now + Duration::from_secs(60);
    while stage.now < end {
        stage.now = stage.view.wake_at().unwrap().max(stage.now);
        stage.view.wake(stage.now);
        wakes += 1;
    }
    // Looks every 5 seconds whether the vault has locked itself, and draws nothing.
    assert!(wakes <= 40, "{wakes}");
    assert!(!stage.view.is_changed);
    stage.view.close_all();
    assert_eq!(stage.view.wake_at(), None);
}

#[test]
fn passwords_are_asked_for_only_when_they_are_wanted() {
    let (summary, login) = login("example.com", "someone");
    let id = summary.id;
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    assert!(stage.shows("Password: hidden") && !stage.has_command());
    stage.activate("Show: Password");
    let command = stage.reply(Reply::Login(Box::new(login)));
    assert!(matches!(command, Command::Show(asked) if asked == id));
    assert!(stage.shows("Password: on the screen, not read aloud"));
    // Copying doesn't ask again.
    stage.activate("Copy: Password");
    assert!(!stage.has_command());
    let effects = &stage.view.app.desk.effects;
    let is_copied = |effect: &super::Effect| match effect {
        super::Effect::Copy(text) => text.reveal() == "made-up Pa55word!",
        _ => false,
    };
    assert!(effects.iter().any(is_copied));
    // And after a while it's gone.
    stage.pass(31_000);
    assert!(stage.shows("Password: hidden"));
    stage.activate("Show: Password");
    assert!(stage.has_command());
}

#[test]
fn a_login_that_is_edited_survives_a_lock() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.act("Name", Action::Focus);
    stage.write("My shop");
    stage.overview.borrow_mut().items = None;
    stage.pass(6000);
    assert!(stage.shows("Your vault is locked"));
    stage.overview.borrow_mut().items = Some(Vec::new());
    stage.activate("Unlock");
    assert!(matches!(stage.reply(Reply::Done), Command::Unlock));
    stage.pass(100);
    assert!(stage.shows("My shop"));
}

/// The vault's own memory, read through the system.
#[cfg(target_os = "linux")]
mod memory {
    use std::fs::{File, read_to_string};
    use std::os::unix::fs::FileExt;
    use std::sync::{Mutex, PoisonError};

    /// Another test that looks has everything in its own `part` for a moment, before it's flipped.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// How often `hidden` is there, which has every bit flipped so that it doesn't count itself.
    pub fn count(hidden: &[u8]) -> usize {
        let _only_one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let maps = read_to_string("/proc/self/maps").unwrap();
        let memory = File::open("/proc/self/mem").unwrap();
        let mut part = vec![0; 1 << 16];
        let mut found = 0;
        for line in maps.lines().filter(|line| line.contains(" rw")) {
            let (from, to) = line.split_once(' ').unwrap().0.split_once('-').unwrap();
            let mut at = u64::from_str_radix(from, 16).unwrap();
            let end = u64::from_str_radix(to, 16).unwrap();
            while at < end {
                part.fill(0);
                // Reading `part` into itself would make copies of what is before it.
                let own = part.as_ptr_range();
                let (own_start, own_end) = (own.start as u64, own.end as u64);
                if (own_start..own_end).contains(&at) {
                    at = own_end;
                    continue;
                }
                let stop = if at < own_start {
                    end.min(own_start)
                } else {
                    end
                };
                let most = part.len().min((stop - at) as usize);
                let Ok(size @ 1..) = memory.read_at(&mut part[..most], at) else {
                    // Another test has given this page back meanwhile, but maybe not the next one.
                    at = (at / 4096 + 1) * 4096;
                    continue;
                };
                part.iter_mut().for_each(|byte| *byte = !*byte);
                found += (memchr(&part[..size], hidden[0]))
                    .filter(|start| part[*start..].starts_with(hidden))
                    .count();
                at += size as u64;
                if size == most && at < stop {
                    at -= (hidden.len() - 1) as u64;
                }
            }
        }
        found
    }

    fn memchr(all: &[u8], byte: u8) -> impl Iterator<Item = usize> + '_ {
        let mut from = 0;
        std::iter::from_fn(move || {
            // The iterators of slices are fast, even in tests.
            let next = all[from..].iter().position(|own| *own == byte)?;
            from += next + 1;
            Some(from - 1)
        })
    }
}

/// A password that nobody else has, so that other tests don't disturb this one.
fn random_letters() -> Vec<char> {
    let bytes = crate::crypto::random_array::<20>();
    bytes.map(|byte| char::from(b'a' + byte % 26)).into()
}

#[test]
fn typed_secrets_stay_in_their_own_field() {
    let letters = random_letters();
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    for letter in &letters {
        stage.write(&letter.to_string());
        let tree = format!("{:?}", stage.tree);
        assert!(tree.contains("PasswordInput"));
        // Neither the letter nor how many there are.
        assert!(!tree.contains(&format!("{:?}", letter.to_string())));
        let raw = stage
            .view
            .context()
            .input(|input| format!("{:?}", input.raw.events));
        assert!(!raw.contains("Text") && !raw.contains("key: "), "{raw}");
    }
    let hidden: Vec<_> = letters.iter().map(|letter| !(*letter as u8)).collect();
    #[cfg(target_os = "linux")]
    {
        // Only the field itself has it, although it was shown too.
        stage.activate("Show: Master password");
        stage.pass(100);
        stage.pixels();
        assert_eq!(memory::count(&hidden), 1);
    }
    stage.activate("Continue");
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("no password");
    };
    let is_right = (password.reveal().bytes().zip(&hidden)).all(|(byte, hidden)| byte == !hidden);
    assert!(is_right && password.reveal().len() == letters.len());
    #[cfg(target_os = "linux")]
    {
        assert_eq!(memory::count(&hidden), 1);
        drop(password);
        assert_eq!(memory::count(&hidden), 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_password_that_was_shown_is_gone_from_memory() {
    let letters = random_letters();
    let hidden: Vec<_> = letters.iter().map(|letter| !(*letter as u8)).collect();
    let (summary, mut login) = login("example.com", "someone");
    let mut password = String::with_capacity(letters.len());
    password.extend(&letters);
    login.password = crate::secret::SecretString::new(password);
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Show: Password");
    stage.reply(Reply::Login(Box::new(login)));
    stage.pixels();
    assert_eq!(memory::count(&hidden), 1);
    stage.focus(false);
    assert!(stage.shows("Password: hidden"));
    assert_eq!(memory::count(&hidden), 0);
}

#[test]
fn text_for_other_fields_still_goes_there() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.input(Input::Modifiers(Modifiers::NONE));
    stage.act("Search", Action::Focus);
    stage.input(Input::Paste("pasted".into()));
    stage.write(" text");
    assert!(stage.shows("pasted text"));
}

const FOUR_WEBSITES: &str = "name,login_uri,login_username,login_password,login_totp,tags\n\
    bank,\"https://bank.test,https://one.test,https://two.test,https://three.test\",me,\
    made-up-1,otpauth://x,work\n";

/// The person has dropped such a file and wants what is in it.
fn importing() -> Stage {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    let path = stage.folder.path().join("Downloads/a.csv");
    stage.input(Input::Dropped(path));
    let import = import_csv(FOUR_WEBSITES.as_bytes()).unwrap();
    stage.reply(Reply::Csv(Box::new(import)));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Import");
    assert!(stage.shows("Question 1 of 3"));
    stage.pass(ABOVE_TIME_TO_READ);
    stage
}

#[test]
fn a_double_click_answers_one_question_about_a_website() {
    let mut stage = importing();
    stage.click("Yes, use it there too");
    stage.pass(120);
    stage.button(true);
    stage.button(false);
    assert!(stage.shows("Question 2 of 3"));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("No, leave it out");
    assert!(stage.shows("Question 3 of 3"));
}

#[test]
fn a_held_key_answers_one_question_about_a_website() {
    let mut stage = importing();
    stage.act("Yes, use it there too", Action::Focus);
    for repeat in 0..60 {
        stage.input(Input::Key {
            which: Key::Enter as u32,
            key: Some(Key::Enter),
            text: None,
            is_pressed: true,
            is_repeated: repeat > 0,
        });
        stage.pass(40);
    }
    assert!(stage.shows("Question 2 of 3") && !stage.has_command());
}

#[test]
fn says_what_is_lost_where_the_file_can_be_deleted() {
    let mut stage = importing();
    for _ in 0..3 {
        stage.click("No, leave it out");
        stage.pass(ABOVE_TIME_TO_READ);
    }
    let command = stage.reply(Reply::CsvStored(1));
    assert!(matches!(command, Command::StoreCsv(_)));
    assert!(stage.shows("Delete the file"));
    assert!(!stage.shows("Everything in the file"));
    for left_out in ["two-factor", "tags", "3 websites that you said no to"] {
        assert!(stage.shows(left_out), "{left_out}");
    }
}

#[test]
fn deleting_needs_two_clicks_that_are_apart() {
    let (summary, _) = login("example.com", "someone");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Delete…");
    stage.activate("Delete");
    stage.click("Delete");
    assert!(!stage.has_command());
    stage.pass(ABOVE_TIME_TO_READ);
    // The browser brings the window to the front, right where the person clicks.
    stage.point_at("Delete");
    stage.focus(false);
    stage.hear(Message::Show);
    stage.focus(true);
    stage.button(true);
    stage.button(false);
    assert!(!stage.has_command());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Delete");
    assert!(matches!(stage.command().0, Command::Delete { .. }));
}

#[test]
fn a_login_that_is_edited_survives_everything_else() {
    for how in ["Lock", "Settings", "close"] {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.act("Name", Action::Focus);
        stage.write("My shop");
        stage.activate("Show: Password");
        match how {
            "Lock" => {
                stage.activate("Lock");
                stage.overview.borrow_mut().items = None;
                stage.reply(Reply::Done);
                stage.pass(ABOVE_TIME_TO_READ);
                assert!(stage.shows("The login that you were editing is still here."));
                stage.overview.borrow_mut().items = Some(Vec::new());
                stage.activate("Unlock");
                stage.reply(Reply::Done);
            }
            "Settings" => {
                stage.activate("Settings");
                stage.pass(ABOVE_TIME_TO_READ);
                assert!(!stage.shows("My shop"));
                stage.activate("Back");
            }
            _ => {
                stage.view.close_button(stage.now);
                stage.view.close_all();
                stage.focus(true);
                stage.hear(Message::Show);
            }
        }
        stage.pass(ABOVE_TIME_TO_READ);
        assert!(stage.shows("My shop"), "{how}");
        assert!(stage.shows("Show: Password"), "{how}");
        // Once is enough.
        stage.activate("Cancel");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate("Back");
        stage.pass(ABOVE_TIME_TO_READ);
        assert!(!stage.shows("My shop"), "{how}");
    }
}

#[test]
fn a_save_that_fails_after_closing_is_told() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.act("Name", Action::Focus);
    stage.write("My shop");
    stage.activate("Save");
    stage.view.close_button(stage.now);
    stage.view.close_all();
    assert_eq!(stage.view.size(), None);
    stage.reply(Reply::Failed(crate::Error::Locked));
    assert_eq!(stage.view.size(), Some(Size::Small));
    assert!(stage.shows("isn't saved yet"));
    stage.focus(true);
    stage.hear(Message::Show);
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.shows("My shop"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_password_that_arrives_after_closing_is_dropped() {
    let letters = random_letters();
    let hidden: Vec<_> = letters.iter().map(|letter| !(*letter as u8)).collect();
    let (summary, mut login) = login("example.com", "someone");
    let mut password = String::with_capacity(letters.len());
    password.extend(&letters);
    login.password = crate::secret::SecretString::new(password);
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Show: Password");
    stage.view.close_button(stage.now);
    let (_, sender) = stage.command();
    // Whether it's refused here or not, nobody keeps it.
    drop(sender.send(Reply::Login(Box::new(login))));
    assert_eq!(memory::count(&hidden), 0);
    assert_eq!(stage.view.wake_at(), None);
}

#[test]
fn passwords_are_only_shown_in_front() {
    let (summary, login) = login("example.com", "someone");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Show: Password");
    // Such as for the prompt of Windows Hello.
    stage.focus(false);
    stage.reply(Reply::Login(Box::new(login)));
    assert!(stage.shows("Password: hidden"));
    stage.focus(true);
    assert!(stage.shows("Password: on the screen, not read aloud"));
    stage.focus(false);
    assert!(stage.shows("Password: hidden"));
    stage.focus(true);
    assert!(stage.shows("Password: hidden"));

    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("New login");
    stage.activate("Show: Password");
    assert!(stage.shows("Hide: Password"));
    stage.focus(false);
    assert!(stage.shows("Show: Password"));
}

#[test]
fn other_letters_look_different() {
    let picture = |name: &str| {
        let mut stage = Stage::new(overview(None));
        let _answers = stage.ask(What::Agree(Question::SignWithPasskey {
            page: shown("example.com"),
            user_name: Name::new(name),
        }));
        stage.pass(100);
        stage.pixels()
    };
    assert!(picture("\u{5f20}\u{4f1f}") != picture("\u{674e}\u{5a1c}"));
    assert!(picture("ab") == picture("ab"));
}

#[test]
fn files_on_other_computers_are_not_opened() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    for path in [r"\\server\share\a.csv", "//server/share/a.csv"] {
        stage.input(Input::Dropped(path.into()));
        assert!(!stage.has_command(), "{path}");
        assert!(stage.shows("That file is on another computer"));
    }
}

#[test]
fn what_failed_again_is_told_again() {
    let mut stage = Stage::new(overview(None));
    let full = || Message::Backups(Err(crate::Error::Refused("full")));
    let broken = || Message::SetUp(Err(crate::Error::Refused("broken")));
    stage.hear(full());
    stage.hear(broken());
    assert!(stage.shows("Full.") && stage.shows("Broken."));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Close this message");
    // The person has tried this again, but not the backup.
    stage.hear(broken());
    stage.hear(full());
    assert!(stage.shows("Broken.") && !stage.shows("Full."));
}

const GOOD_PASSWORD: &str = "orbit velvet canyon maple tractor lunch";
const FOOTER: &str = "Test passwords only: this vault hasn't been reviewed by outside experts yet.";

/// The first start, where the person has to type words of the new recovery code.
fn checking_the_paper() -> Stage {
    let mut stage = Stage::opened(Overview {
        exists: false,
        ..overview(None)
    });
    stage.activate("Create my vault");
    stage.pass(ABOVE_TIME_TO_READ);
    for _ in 0..2 {
        stage.write(GOOD_PASSWORD);
        stage.hit(Key::Enter);
        stage.pass(ABOVE_TIME_TO_READ);
    }
    stage.activate("I have written them down");
    stage.pass(ABOVE_TIME_TO_READ);
    stage
}

#[test]
fn words_that_were_hidden_stay_hidden() {
    let mut stage = checking_the_paper();
    let [hide, show] = (1..=24)
        .map(|number| ["Hide", "Show"].map(|text| format!("{text}: Word {number}")))
        .find(|[hide, _]| stage.find(hide).is_some())
        .unwrap();
    stage.write("abandon");
    stage.activate(&hide);
    stage.focus(false);
    assert!(stage.shows(&show));
    stage.focus(true);
    assert!(stage.shows(&show));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate(&show);
    stage.pass(60_000);
    assert!(stage.shows(&hide));
}

#[test]
fn a_shown_password_in_a_field_hides_by_itself() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.activate("Show: Password");
    stage.act("Password", Action::Focus);
    stage.pass(20_000);
    // Whoever is typing still wants to see it.
    stage.write("a");
    stage.pass(29_000);
    assert!(stage.shows("Hide: Password"));
    stage.pass(1_100);
    assert!(stage.shows("Show: Password"));
    stage.activate("Show: Password");
    stage.pass(29_000);
    assert!(stage.shows("Hide: Password"));
}

#[test]
fn the_page_stays_where_it_is_when_a_secret_comes_or_goes() {
    let (other, _) = login("example.org", "someone");
    let (summary, mut login) = login("example.com", "someone");
    let day = 86_400;
    let times: Vec<_> = (0..10).map(|place| 1_700_000_000 + place * day).collect();
    login.previous.extend(times.iter().map(|time| Previous {
        password: "older".into(),
        replaced: *time,
    }));
    let name = |place: usize| format!("Until {}", super::date::date(times[place]));
    let mut stage = Stage::opened(overview(Some(vec![summary, other])));
    stage.activate("example.com, someone");
    stage.pass(ABOVE_TIME_TO_READ);
    let top = stage.place("Edit").top();
    stage.activate("Show the note and older passwords");
    stage.reply(Reply::Login(Box::new(login)));
    stage.input(Input::PointerMoved(Pos2::new(700.0, 400.0)));
    stage.scroll_down();
    stage.click(&format!("Show: {}", name(8)));
    let (show, hide) = (format!("Show: {}", name(9)), format!("Hide: {}", name(9)));
    let before = stage.place(&show).top();
    stage.click(&show);
    stage.pass(100);
    assert!((stage.place(&hide).top() - before).abs() < 24.0);
    stage.click(&hide);
    stage.pass(100);
    assert!((stage.place(&show).top() - before).abs() < 24.0);
    // Another login begins at its top, also if not all of it fits.
    stage.resize([760, 300]);
    assert!(stage.place("Edit").top() < 0.0);
    stage.activate("example.org, someone");
    stage.pass(ABOVE_TIME_TO_READ);
    assert_eq!(stage.place("Edit").top(), top);
}

#[test]
fn a_new_page_scrolls_before_the_mouse_moves() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.click("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    let before = stage.place("Import").top();
    stage.scroll_down();
    assert!(stage.place("Import").top() < before - 100.0);
}

#[test]
fn a_new_master_password_leaves_the_screen_as_soon_as_it_is_sent() {
    let sent = |old: &str| {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate("Change…");
        stage.pass(ABOVE_TIME_TO_READ);
        for password in [old, GOOD_PASSWORD, GOOD_PASSWORD] {
            stage.write(password);
            stage.hit(Key::Enter);
        }
        assert!(stage.has_command());
        stage.pixels()
    };
    assert!(sent("short") == sent("another length"));
}

#[test]
fn whatever_gets_the_keyboard_can_be_seen() {
    for (page, wanted) in [
        ("New login", ["Address 1", "Note", "Save"]),
        ("Settings", ["Import…", "Change…", "Restore…"]),
        (
            "Change…",
            ["New master password", "Type it again", "Continue"],
        ),
    ] {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.resize(Size::Full.smallest().map(|side| side as u32));
        if page == "Change…" {
            stage.activate("Settings");
            stage.pass(ABOVE_TIME_TO_READ);
        }
        stage.activate(page);
        stage.pass(ABOVE_TIME_TO_READ);
        let end = f64::from(stage.place(FOOTER).top());
        let mut seen = Vec::new();
        for _ in 0..25 {
            stage.hit(Key::Tab);
            stage.pass(400);
            let (name, place) = (stage.focused().label(), stage.focused().bounds().unwrap());
            assert!(place.y0 >= 0.0 && place.y1 <= end, "{name:?}");
            seen.extend(name.map(str::to_owned));
        }
        assert!(wanted.iter().all(|name| seen.iter().any(|it| it == name)));
    }
}

#[test]
fn a_question_begins_at_its_top() {
    let mut stage = Stage::new(overview(None));
    stage.resize([420, 200]);
    let _answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.place("Unlock your vault").top() > 0.0);
    assert!(stage.place("Master password").bottom() > 200.0);
}

#[test]
fn closing_the_news_leaves_the_page_where_it_is() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.hear(Message::Backups(Err(crate::Error::Refused("full"))));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::PointerMoved(Pos2::new(700.0, 400.0)));
    stage.scroll_down();
    let before = stage.place("Save");
    stage.click("Close this message");
    stage.pass(ABOVE_TIME_TO_READ);
    // It was at its end, and still is.
    assert_eq!(stage.place("Save"), before);
}

/// A page with a field for a secret, right after the one before it.
fn after_the_words() -> Stage {
    let code = crate::recovery::RecoveryCode::generate();
    let mut stage = Stage::opened(overview(None));
    stage.activate("Forgot your master password? Restore a backup");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Dropped("/somewhere/a.rbvault".into()));
    stage.activate("Back");
    assert!(stage.shows("Type your recovery code"));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Paste(code.words().reveal().into()));
    stage.hit(Key::Enter);
    assert!(stage.shows("Choose a new master password"));
    stage
}

/// Fills in both fields, and returns what the vault gets.
fn restore_with_good_password(stage: &mut Stage) -> SecretString {
    for _ in 0..2 {
        stage.write(GOOD_PASSWORD);
        stage.hit(Key::Enter);
    }
    let (Command::Restore { password, .. }, _) = stage.command() else {
        panic!("another command");
    };
    password
}

#[test]
fn letters_count_at_once_on_the_next_page() {
    let mut stage = after_the_words();
    stage.write(GOOD_PASSWORD);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hit(Key::Enter);
    stage.write(GOOD_PASSWORD);
    stage.hit(Key::Enter);
    assert!(matches!(stage.command(), (Command::Restore { .. }, _)));

    // After a click too.
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Change…");
    // Corrected at once.
    stage.write("thr");
    stage.hit(Key::Backspace);
    stage.write("e one from now");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.hit(Key::Enter);
    for _ in 0..2 {
        stage.write(GOOD_PASSWORD);
        stage.hit(Key::Enter);
    }
    let Command::ChangePassword { old, .. } = stage.reply(Reply::Failed(crate::Error::WrongKey))
    else {
        panic!("another command");
    };
    assert_eq!(old.reveal(), "the one from now");

    // Not if the vault has changed the page.
    assert!(stage.shows("That isn't your master password."));
    stage.write("letters");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("another one");
    for _ in 0..3 {
        stage.hit(Key::Enter);
    }
    let (Command::ChangePassword { old, .. }, _) = stage.command() else {
        panic!("another command");
    };
    assert_eq!(old.reveal(), "another one");
}

#[test]
fn only_letters_count_at_once_on_the_next_page() {
    let mut stage = after_the_words();
    stage.click("Back");
    stage.click("Show: New master password");
    for key in [Key::Enter, Key::Tab, Key::Escape] {
        stage.hit(key);
        let focused = stage.focused().label();
        assert_eq!(focused, Some("New master password"), "{key:?}");
    }
    assert!(stage.shows("Show: New master password"));
    // Held down since the last page.
    stage.input(Input::Key {
        which: 1,
        key: Some(Key::X),
        text: Some("x"),
        is_pressed: true,
        is_repeated: true,
    });
    stage.pass(ABOVE_TIME_TO_READ);
    let password = restore_with_good_password(&mut stage);
    assert_eq!(password.reveal(), GOOD_PASSWORD);
}

#[test]
fn letters_for_something_else_get_into_no_field() {
    let changes: [fn(&mut Stage); 5] = [
        |stage| {
            stage.focus(false);
            stage.hear(Message::Show);
            stage.focus(true);
        },
        |stage| stage.hear(Message::Backups(Err(crate::Error::Refused("full")))),
        |stage| {
            stage.hear(Message::Backups(Err(crate::Error::Refused("full"))));
            stage.pass(ABOVE_TIME_TO_READ);
            stage.activate("Close this message");
        },
        |stage| {
            let _answers = stage.ask(sign_in());
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("No");
        },
        |stage| {
            stage.focus(false);
            stage.focus(true);
        },
    ];
    for (place, change) in changes.into_iter().enumerate() {
        let mut stage = after_the_words();
        change(&mut stage);
        stage.write("letters");
        stage.pass(ABOVE_TIME_TO_READ);
        let password = restore_with_good_password(&mut stage);
        assert_eq!(password.reveal(), GOOD_PASSWORD, "{place}");
    }

    let mut stage = after_the_words();
    let answers = stage.ask(unlock());
    stage.write("letters");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("a");
    stage.hit(Key::Enter);
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("another answer");
    };
    assert_eq!(password.reveal(), "a");
}

/// The second click comes when the page has changed already.
fn double_click(stage: &mut Stage, name: &str) {
    stage.click(name);
    stage.pass(100);
    stage.button(true);
    stage.button(false);
    stage.pass(ABOVE_TIME_TO_READ);
}

#[test]
fn a_double_click_takes_one_step() {
    let mut stage = checking_the_paper();
    for text in [
        "Write down your recovery code",
        "Choose a master password",
        "Create my vault",
    ] {
        double_click(&mut stage, "Back");
        assert!(stage.shows(text), "{text}");
    }
    double_click(&mut stage, "Create my vault");
    assert!(stage.shows("Choose a master password"));

    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Change…");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("the one from now");
    stage.hit(Key::Enter);
    stage.write(GOOD_PASSWORD);
    stage.hit(Key::Enter);
    stage.write(GOOD_PASSWORD);
    stage.activate("Someone may know my old password");
    let written = "I have written them down";
    assert!(!takes_the_next_click(&mut stage, "Continue", written));
    stage.activate(written);
    stage.pass(ABOVE_TIME_TO_READ);
    for text in ["Write down your recovery code", "Your master password now"] {
        double_click(&mut stage, "Back");
        assert!(stage.shows(text), "{text}");
    }

    let mut stage = after_the_words();
    stage.pass(ABOVE_TIME_TO_READ);
    for text in ["Type your recovery code", "Another file"] {
        double_click(&mut stage, "Back");
        assert!(stage.shows(text), "{text}");
    }

    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Read a file…");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Dropped("/somewhere/a.rbmove".into()));
    stage.activate("Back");
    assert!(stage.shows("Type the 12 words"));
    stage.pass(ABOVE_TIME_TO_READ);
    double_click(&mut stage, "Back");
    assert!(stage.shows("Another file"));
}

/// Whether `other` works right after `name`, which has changed the page.
fn takes_the_next_click(stage: &mut Stage, name: &str, other: &str) -> bool {
    stage.activate(name);
    stage.pass(100);
    stage.activate(other);
    let is_taken = !stage.shows(other);
    stage.pass(ABOVE_TIME_TO_READ);
    is_taken
}

#[test]
fn the_page_beside_the_list_waits_when_it_changes() {
    let (summary, login) = login("example.com", "someone");
    let opened = login.clone();
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Show: Password");
    stage.reply(Reply::Login(Box::new(login)));
    assert!(!takes_the_next_click(&mut stage, "Edit", "Cancel"));
    assert!(!takes_the_next_click(&mut stage, "Cancel", "Delete…"));
    stage.activate("Delete…");
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(!takes_the_next_click(&mut stage, "Keep it", "Delete…"));

    // The same when the vault has answered.
    let waits = |stage: &mut Stage, reply: Reply| {
        stage.reply(reply);
        stage.activate("Delete…");
        let waits = stage.shows("Delete…");
        stage.pass(ABOVE_TIME_TO_READ);
        waits
    };
    stage.activate("Edit");
    stage.reply(Reply::Login(Box::new(opened)));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Save");
    assert!(waits(&mut stage, Reply::Done));
    stage.activate("Delete…");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Delete");
    assert!(waits(&mut stage, Reply::Failed(crate::Error::NotFound)));

    stage.hear(Message::Backups(Err(crate::Error::Refused("full"))));
    stage.pass(ABOVE_TIME_TO_READ);
    let close = "Close this message";
    assert!(!takes_the_next_click(&mut stage, close, "Delete…"));
}

#[test]
fn everything_fits_into_the_smallest_window() {
    let (summary, _) = login("accounts.example.com", "someone@mail.example");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    let [width, height] = Size::Full.smallest();
    stage.resize([width as u32, height as u32]);
    stage.activate("accounts.example.com, someone@mail.example");
    stage.pass(ABOVE_TIME_TO_READ);
    let list = stage.place("Search").right();
    let names = ["Delete…", "Edit", "Show: Password", "Copy: Password"];
    let places = names.map(|name| stage.place(name));
    for (name, place) in names.iter().zip(places) {
        assert!(place.left() > list && place.right() < width, "{name}");
        assert!(place.bottom() < height, "{name}");
    }
    assert!(stage.place("accounts.example.com").right() < places[0].left());
    let pins = stage.place("Password: hidden").left() + 10.0 * super::look::PIN;
    assert!(pins < places[2].left());

    // A long message takes several lines.
    stage.input(Input::Dropped("//server/share/a.csv".into()));
    let message = stage.place(super::folders::ELSEWHERE);
    assert!(message.left() > 0.0 && message.right() < width);
    let (_, node) = stage.find(super::folders::ELSEWHERE).unwrap();
    assert_eq!(node.live(), Some(Live::Polite));
    // And isn't in the way.
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.shows("How your vault is protected"));
    stage.activate("Back");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("New login");
    let random = stage.place("Make a random one").right();
    assert!(random + 10.0 < stage.place("Shorter").left());
}

#[test]
fn a_message_stays_for_its_whole_time() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    // Nothing happens until just before the next look at the vault.
    stage.now = stage.view.wake_at().unwrap();
    stage.view.wake(stage.now);
    stage.pass(100);
    stage.now += Duration::from_millis(4500);
    stage.hear(Message::SetUp(Ok(Method::WindowsHello)));
    stage.pass(3000);
    assert!(stage.shows("It works once you have typed"));
    stage.pass(1100);
    assert!(!stage.shows("It works once you have typed"));
}

#[test]
fn long_news_can_always_be_closed() {
    let files = |count: usize| -> Vec<_> {
        let name = |place| format!("/backups/2026-12-29 14-05 {place:06}.rbvault").into();
        (0..count).map(name).collect()
    };
    for is_open in [true, false] {
        let mut stage = if is_open {
            Stage::opened(overview(Some(Vec::new())))
        } else {
            Stage::new(overview(None))
        };
        stage.resize([720, 480]);
        stage.hear(Message::Backups(Ok(crate::setup::Notices {
            foreign: files(100),
            foreign_of_earlier_codes: files(100),
            ..Default::default()
        })));
        stage.pass(ABOVE_TIME_TO_READ);
        let close = stage.place("Close this message");
        if is_open {
            assert!(stage.place("New login").top() > close.bottom());
            assert!(stage.place("Settings").top() > stage.place("Search").bottom());
            stage.click("Close this message");
            assert!(!stage.shows("These backups"));
        } else {
            // All of it can be scrolled to.
            assert!(close.top() > 1000.0);
            stage.activate("Close this message");
            assert_eq!(stage.view.size(), None);
        }
    }
}

#[test]
fn nothing_moves_while_nobody_can_see_it() {
    let mut stage = Stage::opened(overview(None));
    stage.click("Unlock");
    stage.pass(400);
    let draws = |stage: &mut Stage| {
        let mut count = 0;
        for _ in 0..50 {
            stage.now += Duration::from_millis(20);
            stage.view.wake(stage.now);
            count += usize::from(std::mem::take(&mut stage.view.is_changed));
        }
        count
    };
    assert!(draws(&mut stage) > 40);
    stage.view.cover(true, stage.now);
    stage.view.is_changed = false;
    assert_eq!(draws(&mut stage), 0);
    stage.view.cover(false, stage.now);
    assert!(draws(&mut stage) > 40);

    // The same without the main window, while a password is checked.
    let mut stage = Stage::new(overview(None));
    let _answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("a");
    stage.hit(Key::Enter);
    assert!(draws(&mut stage) > 40);
    stage.view.cover(true, stage.now);
    stage.view.is_changed = false;
    assert_eq!(draws(&mut stage), 0);
}

#[test]
fn the_settings_say_when_the_vault_really_locks() {
    use crate::session::{OPEN_FOR, OPEN_FOR_WITH_METHOD};
    for (method, time) in [
        (Some(Method::TouchId), OPEN_FOR_WITH_METHOD),
        (Some(Method::WindowsHello), OPEN_FOR_WITH_METHOD),
        (None, OPEN_FOR),
    ] {
        let mut stage = Stage::opened(Overview {
            method,
            ..overview(Some(Vec::new()))
        });
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        let minutes = time.as_secs() / 60;
        assert!(stage.shows(&format!("after {minutes} minutes.")));
    }
}

#[test]
fn enter_goes_to_the_next_field_only() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Change…");
    stage.pass(ABOVE_TIME_TO_READ);
    for text in ["the one from now", GOOD_PASSWORD, GOOD_PASSWORD] {
        assert!(!stage.has_command());
        stage.write(text);
        stage.hit(Key::Enter);
    }
    let (Command::ChangePassword { old, new, .. }, _) = stage.command() else {
        panic!("another command");
    };
    assert_eq!(old.reveal(), "the one from now");
    assert_eq!(new.reveal(), GOOD_PASSWORD);

    let mut stage = checking_the_paper();
    stage.write("abandon");
    stage.hit(Key::Enter);
    assert!(!stage.shows("isn't right"));
}

#[test]
fn an_old_problem_goes_with_the_next_file() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Import…");
    stage.pass(ABOVE_TIME_TO_READ);
    let open = |stage: &mut Stage, path: &str| {
        stage.act("Another file", Action::Focus);
        for _ in 0..30 {
            stage.hit(Key::Backspace);
        }
        stage.write(path);
        stage.activate("Open this file");
    };
    open(&mut stage, "//server/share/a.csv");
    assert!(stage.shows("on another computer"));
    open(&mut stage, "/a.csv");
    stage.reply(Reply::Failed(crate::Error::NotFound));
    assert!(stage.shows("isn't there any more"));
    assert!(!stage.shows("on another computer"));
}

/// With a clipboard, this would replace what the person has copied.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_that_failed_isnt_shown_as_done() {
    if ["DISPLAY", "WAYLAND_DISPLAY"].map(std::env::var_os) != [None, None] {
        println!("SKIPPED, there is a clipboard");
        return;
    }
    let mut stage = Stage::opened(overview(None));
    stage.view.app.desk.copy("made up".into());
    let (opener, messages) = super::Opener::new();
    let mut all = super::All {
        opener,
        messages,
        view: stage.view,
        clipboard: super::Clipboard::default(),
        shell: None,
        is_over: false,
    };
    all.follow_effects();
    stage.view = all.view;
    stage.look();
    let text = "Copying doesn't work here. You can show it and type it.";
    let refused = stage.place(text).width();
    // What was done has a check mark, and is wider.
    stage.view.app.desk.toast(text);
    stage.pass(100);
    stage.view.refresh(stage.now);
    stage.look();
    assert!(stage.place(text).width() > refused);
}
