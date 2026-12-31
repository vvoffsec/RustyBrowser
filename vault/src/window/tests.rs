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
use super::look::Look;
use super::person::{Answer, Ask, Message, What};
use super::view::{Input, Size, View};
use crate::desk::{Command, Overview, Reply};
use crate::device::Protection;
use crate::model::{About, Address, ItemId, Login, Matching, Previous, Summary};
use crate::presence::Method;
use crate::secret::SecretString;
use crate::session::{Choice, Question, Replaced, TIME_TO_READ};
use crate::setup::LastCopy;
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
        never_save: Vec::new(),
        method: Some(Method::WindowsHello),
        method_needs_password: false,
        protection: Some(Protection::Chip),
        keys_may_be_swapped: false,
        restore_not_confirmed: false,
        sign_ins_do_not_fit: false,
        device_does_not_fit: false,
        backups: Vec::new(),
    }
}

fn same(overview: &Overview) -> Overview {
    Overview {
        items: overview.items.clone(),
        never_save: overview.never_save.clone(),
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
        wider: None,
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
    stage.pass(ABOVE_TIME_TO_READ);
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
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Sign in");
    assert!(matches!(answers.try_recv(), Ok(Answer::Yes)));

    let mut stage = Stage::new(overview(None));
    stage.hear(Message::Show);
    stage.pass(100);
    stage.now += Duration::from_secs(3);
    stage.click("Unlock");
    assert!(!stage.has_command());
    stage.pass(ABOVE_TIME_TO_READ);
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
fn nothing_stays_readable_once_the_vault_is_locked() {
    let mut stage = with_password_shown("made up");
    assert!(stage.view.secrets() > 0);
    stage.overview.borrow_mut().items = None;
    stage.hear(Message::Locked);
    // The session answers from another thread.
    stage.pass(100);
    assert_eq!(stage.view.secrets(), 0);
    assert!(stage.shows("Your vault is locked") && !stage.shows("shop.example"));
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
fn a_shown_password_in_a_field_has_all_its_letters() {
    let picture = |password: &str| {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.activate("Show: Password");
        stage.act("Password", Action::Focus);
        stage.write(password);
        // Only the caret moves, and it isn't here any more. The last letter has its place at once.
        stage.act("User name", Action::Focus);
        let pixels = right_side(&mut stage);
        stage.pass(300);
        assert!(pixels == right_side(&mut stage), "{password}");
        pixels
    };
    let end = "0123456789".repeat(6);
    assert!(picture(&format!("ab{end}")) != picture(&format!("cd{end}")));
    assert!(picture(&end) != picture(&format!("ab{end}")));
    for count in 45..65 {
        let start = "a".repeat(count);
        assert!(picture(&format!("{start}b")) != picture(&format!("{start}c")));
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
fn a_question_comes_back_to_the_front() {
    let mut stage = Stage::new(overview(None));
    // Without a question, there is nothing to raise, and no window opens.
    stage.hear(Message::Raise);
    assert!(!stage.view.wants_front && stage.view.size().is_none());

    let answers = stage.ask(sign_in());
    stage.pass(ABOVE_TIME_TO_READ);
    // The person sees it, so it mustn't start again.
    stage.hear(Message::Raise);
    assert!(!stage.view.wants_front);
    stage.focus(false);
    stage.hear(Message::Raise);
    assert!(std::mem::take(&mut stage.view.wants_front));

    stage.focus(true);
    stage.activate("Sign in");
    assert!(answers.try_recv().is_err());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Sign in");
    assert!(matches!(answers.try_recv(), Ok(Answer::Yes)));

    // Nobody asks any more.
    stage.focus(false);
    stage.hear(Message::Raise);
    assert!(!stage.view.wants_front);
}

/// The Tab key comes to the no first, and each of these times is a new first one.
#[test]
fn a_question_that_comes_back_has_no_button_chosen() {
    let ways: [fn(&mut Stage); 2] = [
        |stage| {
            stage.focus(false);
            stage.focus(true);
        },
        |stage| {
            stage.focus(false);
            stage.hear(Message::Raise);
            stage.focus(true);
        },
    ];
    for comes_back in ways {
        for tabs in 0..=1 {
            let mut stage = Stage::new(overview(None));
            let answers = stage.ask(sign_in());
            stage.pass(ABOVE_TIME_TO_READ);
            stage.hit(Key::Tab);
            comes_back(&mut stage);
            stage.pass(ABOVE_TIME_TO_READ);
            tab_and_enter(&mut stage, tabs);
            match tabs {
                0 => assert!(answers.try_recv().is_err()),
                _ => assert!(matches!(answers.try_recv(), Ok(Answer::No))),
            }
        }
    }
}

#[test]
fn a_question_that_comes_back_keeps_the_keyboard_in_its_field() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("a");
    stage.focus(false);
    stage.hear(Message::Raise);
    stage.focus(true);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("b");
    stage.hit(Key::Enter);
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("another answer");
    };
    assert_eq!(password.reveal(), "ab");
}

#[test]
fn a_question_only_comes_back_some_times() {
    let mut stage = Stage::new(overview(None));
    let raised = |stage: &mut Stage| {
        stage.focus(false);
        (0..100)
            .filter(|_| {
                stage.hear(Message::Raise);
                std::mem::take(&mut stage.view.wants_front)
            })
            .count()
    };
    for _ in 0..2 {
        let _answers = stage.ask(sign_in());
        assert_eq!(raised(&mut stage), 10);
    }
}

#[test]
fn the_prompt_of_the_system_keeps_the_keyboard() {
    let mut stage = Stage::new(overview(None));
    let _answers = stage.ask(What::Unseal {
        question: Question::UnlockByPerson,
        method: Method::WindowsHello,
        was_closed: false,
    });
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Use Windows Hello");
    stage.focus(false);
    stage.view.wants_front = false;
    stage.hear(Message::Raise);
    assert!(!stage.view.wants_front);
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
const LOST_PASTE: &str = "What you pasted is missing";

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
fn what_a_question_has_no_use_for_is_missing_however_slowly_it_comes() {
    let after = |typed: fn(&mut Stage)| {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.act("Password", Action::Focus);
        stage.write("a");
        let _answers = stage.ask(sign_in());
        stage.pass(ABOVE_TIME_TO_READ);
        typed(&mut stage);
        stage
    };
    let types: [fn(&mut Stage); 3] = [
        |stage| stage.write("b"),
        |stage| stage.input(Input::Composed("b")),
        |stage| stage.input(Input::Paste("b".into())),
    ];
    for typed in types {
        let mut stage = after(typed);
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("No");
        assert!(stage.shows(MISSING));
        // Nobody waits for the answer any more.
        let mut stage = after(|stage| stage.hear(Message::Close));
        stage.pass(ABOVE_TIME_TO_READ);
        typed(&mut stage);
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Close");
        assert!(stage.shows(MISSING));
    }
    // The space bar is for the button here.
    let mut stage = after(|stage| stage.act("No", Action::Focus));
    stage.write(" ");
    assert!(!stage.view.has_question() && !stage.shows(MISSING));
}

/// As the system's side does it.
fn ask_for_paste(stage: &mut Stage) -> Option<u64> {
    let modifiers = Modifiers::COMMAND | Modifiers::CTRL;
    stage.input(Input::Modifiers(modifiers));
    stage.key(Key::V, true);
    let number = stage.view.wants_paste(Key::V as u32, Some(Key::V));
    stage.key(Key::V, false);
    stage.input(Input::Modifiers(Modifiers::default()));
    number
}

#[test]
fn a_paste_goes_only_where_the_person_wanted_it() {
    let pasted = |number, text: &str| Message::Pasted(number, Some(text.into()));
    let mut stage = Stage::new(overview(Some(Vec::new())));
    stage.hear(Message::Show);
    assert!(ask_for_paste(&mut stage).is_none());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("New login");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.act("User name", Action::Focus);
    let number = ask_for_paste(&mut stage).unwrap();
    // Another program can take its time.
    stage.pass(3_000);
    stage.hear(pasted(number, "someone"));
    assert!(stage.shows("someone"));
    // The person has gone on, and the field that they are in now has everything.
    let number = ask_for_paste(&mut stage).unwrap();
    stage.act("Password", Action::Focus);
    stage.write("a");
    stage.hear(pasted(number, "late"));
    assert!(!stage.shows("late"));
    assert!(!stage.shows(MISSING));
    // Here it's the field with the password that gets nothing, and says so at once.
    let old = ask_for_paste(&mut stage).unwrap();
    stage.act("User name", Action::Focus);
    assert!(stage.shows(MISSING));
    // An old one doesn't come instead of the one that was asked for last.
    let number = ask_for_paste(&mut stage).unwrap();
    stage.hear(pasted(old, "secret"));
    assert!(!stage.shows("secret"));
    stage.hear(Message::Pasted(old, None));
    stage.hear(pasted(number, " else"));
    assert!(stage.shows("someone else"));
    // Another window has come to the front.
    stage.act("Password", Action::Focus);
    stage.hit(Key::Backspace);
    assert!(!stage.shows(MISSING));
    ask_for_paste(&mut stage).unwrap();
    stage.focus(false);
    stage.focus(true);
    assert!(stage.shows(MISSING));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("a");
    stage.hit(Key::Backspace);
    assert!(!stage.shows(MISSING));
    // A question has come.
    let number = ask_for_paste(&mut stage).unwrap();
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
fn a_part_of_the_master_password_never_counts() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    // Too early, so what comes after it would be a part of the password.
    let write = |stage: &mut Stage| {
        for letter in "12345678".chars() {
            stage.write(&letter.to_string());
            stage.pass(120);
        }
        stage.hit(Key::Enter);
    };
    write(&mut stage);
    assert!(answers.try_recv().is_err());
    stage.pass(ABOVE_TIME_TO_READ);
    write(&mut stage);
    let Ok(Answer::Password(password)) = answers.try_recv() else {
        panic!("no password");
    };
    assert_eq!(password.reveal(), "12345678");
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
    assert!(matches!(answer(save(None), 2), Answer::Never));
    assert!(matches!(answer(save(None), 3), Answer::Yes));
    for what in [sign_in(), choose(), unseal(), save(None)] {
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

const NEVER: &str = "Never for this website";

fn save(replaces: Option<Replaced>) -> What {
    What::Agree(Question::SaveLogin {
        page: shown("example.com"),
        username: Name::new("someone"),
        replaces,
    })
}

#[test]
fn never_is_an_answer_only_to_a_new_login() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(save(None));
    // As for every other answer.
    stage.click(NEVER);
    stage.pass(400);
    stage.click(NEVER);
    assert!(answers.try_recv().is_err());
    stage.pass(ABOVE_TIME_TO_READ);
    let place = stage.place(NEVER);
    stage.click(NEVER);
    assert!(matches!(answers.try_recv(), Ok(Answer::Never)));

    let replaced = Replaced {
        login: Name::new("example.com"),
        address: shown("example.com"),
        also_for: Vec::new(),
    };
    let new = What::Agree(Question::NewLogin(shown("example.com")));
    let related = What::Agree(Question::FillRelated {
        page: shown("example.com"),
        login: Name::new("someone"),
    });
    let passkey = What::Agree(Question::CreatePasskey {
        page: shown("example.com"),
        wider: None,
        user_name: Name::new("someone"),
        replaces: None,
    });
    for (what, yes) in [
        (save(Some(replaced)), "Replace password"),
        (new, "Make a password"),
        (related, "Fill it in here"),
        (passkey, "Create passkey"),
        (sign_in(), "Sign in"),
    ] {
        let mut stage = Stage::new(overview(None));
        let _answers = stage.ask(what);
        assert!(!stage.shows(NEVER));
        // A click for the one is never a yes to another one.
        assert!(stage.place(yes).right() < place.left(), "{yes}");
    }
}

#[test]
fn the_person_can_take_a_never_back() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(!stage.shows("Never save a login"));
    let id = ItemId::random();
    let all = vec![
        (id, "example.com".into()),
        (ItemId::random(), "a.test".into()),
    ];
    let mut stage = Stage::opened(Overview {
        never_save: all,
        ..overview(Some(Vec::new()))
    });
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.shows("a.test"));
    stage.activate("Ask again: example.com");
    stage.overview.borrow_mut().never_save.remove(0);
    let command = stage.reply(Reply::Done);
    assert!(
        matches!(command, Command::Delete { id: which, also_from_backups: false, .. } if which == id)
    );
    assert!(!stage.shows("example.com") && stage.shows("a.test"));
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
fn what_comes_to_the_front_takes_no_clicks_at_first() {
    let comes_back: [fn(&mut Stage); 4] = [
        |stage| {
            stage.focus(false);
            stage.pass(ABOVE_TIME_TO_READ);
            // Some systems tell about the click first.
            stage.click("Copy: Password");
            stage.focus(true);
        },
        |stage| {
            stage.view.cover(true, stage.now);
            stage.view.cover(false, stage.now);
        },
        STILL_IN_FRONT[0],
        STILL_IN_FRONT[1],
    ];
    for come_back in comes_back {
        let (summary, _) = login("shop.example", "someone");
        let mut stage = Stage::opened(overview(Some(vec![summary])));
        stage.activate("shop.example, someone");
        stage.pass(ABOVE_TIME_TO_READ);
        come_back(&mut stage);
        stage.point_at("Copy: Password");
        stage.button(true);
        stage.pass(ABOVE_TIME_TO_READ);
        stage.button(false);
        assert!(!stage.has_command());
        come_back(&mut stage);
        // The person clicks on something else that has just been there.
        for _ in 0..5 {
            stage.click("Copy: Password");
            assert!(!stage.has_command());
            stage.pass(200);
        }
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Copy: Password");
        assert!(stage.has_command());
    }
}

/// The person still has the same window in front of them, but it looks a bit different.
const STILL_IN_FRONT: [fn(&mut Stage); 2] = [
    |stage| stage.resize([960, stage.size[1]]),
    // Something small was over a corner of it, or still is.
    |stage| stage.view.cover(false, stage.now),
];

#[test]
fn a_question_takes_the_rest_of_a_password_while_the_window_changes() {
    for change in STILL_IN_FRONT {
        let mut stage = Stage::new(overview(None));
        let answers = stage.ask(unlock());
        // Too early.
        change(&mut stage);
        stage.write("ab");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate("Show: Master password");
        stage.act("Master password", Action::Focus);
        for letter in ["c", "d", "e"] {
            stage.write(letter);
            change(&mut stage);
        }
        stage.click("Cancel");
        stage.hit(Key::Enter);
        assert!(answers.try_recv().is_err());
        stage.pass(ABOVE_TIME_TO_READ);
        stage.write("f");
        change(&mut stage);
        stage.hit(Key::Enter);
        let Ok(Answer::Password(password)) = answers.try_recv() else {
            panic!("no password");
        };
        assert_eq!(password.reveal(), "cdef");

        // The person doesn't see that a button has the keyboard.
        let answers = stage.ask(unlock());
        stage.pass(ABOVE_TIME_TO_READ);
        change(&mut stage);
        stage.act("Cancel", Action::Focus);
        stage.write("a");
        stage.hit(Key::Enter);
        assert!(answers.try_recv().is_err());

        // Without a field, keys can only be for the buttons.
        let answers = stage.ask(sign_in());
        stage.pass(ABOVE_TIME_TO_READ);
        change(&mut stage);
        stage.hit(Key::Escape);
        assert!(answers.try_recv().is_err());
    }
}

#[test]
fn fields_take_everything_while_the_window_changes() {
    for change in STILL_IN_FRONT {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.pass(ABOVE_TIME_TO_READ);
        for name in ["Name", "User name", "Password", "Note"] {
            stage.act(name, Action::Focus);
            stage.write("a");
            change(&mut stage);
            stage.write("bc");
            stage.hit(Key::Backspace);
            stage.input(Input::Composing("n"));
            change(&mut stage);
            stage.input(Input::Composing(""));
            stage.input(Input::Composed("你"));
            let number = ask_for_paste(&mut stage).unwrap();
            change(&mut stage);
            stage.hear(Message::Pasted(number, Some("d".into())));
            stage.pass(200);
        }
        stage.hit(Key::Enter);
        stage.write("e");
        assert!(!stage.shows(MISSING));
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate("Save");
        let (Command::Save { login, .. }, _) = stage.command() else {
            panic!("another command");
        };
        assert_eq!([&login.name, &login.username], ["ab你d", "ab你d"]);
        assert_eq!(login.password.reveal(), "ab你d");
        assert_eq!(login.note.reveal(), "ab你d\ne");
    }
}

#[test]
fn a_click_that_presses_nothing_still_chooses_a_field() {
    let changes: [fn(&mut Stage); 5] = [
        STILL_IN_FRONT[0],
        STILL_IN_FRONT[1],
        |stage| {
            stage.view.cover(true, stage.now);
            stage.view.cover(false, stage.now);
        },
        |stage| {
            stage.focus(false);
            stage.focus(true);
        },
        // Some systems tell about the click first.
        |stage| stage.focus(false),
    ];
    let names = ["Name", "User name", "Password", "Address 1", "Note"];
    let pairs = names.map(|old| names.map(|new| (old, new)));
    for (old, new) in pairs.into_iter().flatten().filter(|(old, new)| old != new) {
        for (place, change) in changes.into_iter().enumerate() {
            for wait in [0, ABOVE_TIME_TO_READ] {
                let case = format!("{old}, {new}, {place}, {wait}");
                let mut stage = Stage::opened(overview(Some(Vec::new())));
                stage.resize([980, 1200]);
                stage.activate("New login");
                stage.pass(ABOVE_TIME_TO_READ);
                if ![old, new].contains(&"Name") {
                    stage.act("Name", Action::Focus);
                    stage.write("Mine");
                }
                stage.act(old, Action::Focus);
                stage.write("old.test");
                change(&mut stage);
                stage.click(new);
                if place == 4 {
                    stage.focus(true);
                }
                stage.pass(wait);
                stage.write("new");
                stage.input(Input::Composed(".te"));
                if let Some(number) = ask_for_paste(&mut stage) {
                    stage.hear(Message::Pasted(number, Some("st".into())));
                }
                assert!(!stage.shows(MISSING), "{case}");
                stage.pass(ABOVE_TIME_TO_READ);
                stage.activate("Save");
                let (Command::Save { login, .. }, _) = stage.command() else {
                    panic!("{case}: another command");
                };
                for name in names {
                    let text = match name {
                        "Name" => &login.name,
                        "User name" => &login.username,
                        "Password" => login.password.reveal(),
                        "Note" => login.note.reveal(),
                        _ => login.addresses.first().map_or("", |it| {
                            it.url.trim_start_matches("https://").trim_end_matches('/')
                        }),
                    };
                    let wanted = match name {
                        _ if name == old => "old.test",
                        _ if name == new => "new.test",
                        "Name" => "Mine",
                        _ => "",
                    };
                    assert!(text == wanted, "{case}: {name} is {text}");
                }
            }
        }
    }
}

#[test]
fn a_field_has_the_keyboard_from_when_the_mouse_is_pressed() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.act("Name", Action::Focus);
    stage.write("a");
    stage.point_at("Password");
    stage.button(true);
    stage.point_at("User name");
    stage.button(false);
    stage.write("made up");
    // Beside a field nothing has it, but only if the click comes in time.
    stage.view.cover(false, stage.now);
    stage.click("Where to use it");
    stage.write("!");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Where to use it");
    stage.write("?");
    stage.activate("Save");
    let (Command::Save { login, .. }, _) = stage.command() else {
        panic!("another command");
    };
    assert_eq!(login.password.reveal(), "made up!");
}

/// A key that stays down for now.
fn down(key: Key, is_repeated: bool) -> Input<'static> {
    Input::Key {
        which: key as u32,
        key: Some(key),
        text: None,
        is_pressed: true,
        is_repeated,
    }
}

/// With the letters of a new name in it, and one that the input method hasn't finished.
fn composing(field: &str) -> Stage {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.pass(ABOVE_TIME_TO_READ);
    if field != "Name" {
        stage.act("Name", Action::Focus);
        stage.write("Mine");
    }
    stage.act(field, Action::Focus);
    stage.input(Input::Composing("ㅇ"));
    stage.input(Input::Composing("안"));
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("안"));
    stage.input(Input::Composing("녕"));
    stage
}

fn saved(stage: &mut Stage) -> Box<Login> {
    stage.activate("Save");
    let (Command::Save { login, .. }, _) = stage.command() else {
        panic!("another command");
    };
    login
}

#[test]
fn unfinished_text_of_an_input_method_stays_in_its_field() {
    let moves: [fn(&mut Stage); 9] = [
        |stage| stage.click("User name"),
        |stage| stage.act("Password", Action::Focus),
        |stage| stage.act("User name", Action::Focus),
        |stage| stage.click("Where to use it"),
        |stage| {
            STILL_IN_FRONT[0](stage);
            stage.click("User name");
        },
        |stage| {
            STILL_IN_FRONT[0](stage);
            stage.click("Where to use it");
        },
        |stage| {
            stage.focus(false);
            stage.focus(true);
        },
        |stage| stage.hear(Message::Backups(Err(crate::Error::Refused("full")))),
        |stage| {
            let _answers = stage.ask(sign_in());
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("No");
        },
    ];
    for (place, go_on) in moves.into_iter().enumerate() {
        for field in ["Name", "Password"] {
            let mut stage = composing(field);
            go_on(&mut stage);
            // The input method doesn't know that this is done.
            stage.input(Input::Composing(""));
            stage.input(Input::Composed("녕"));
            stage.pass(ABOVE_TIME_TO_READ);
            // Nobody has seen it in a row of pins.
            stage.act("Password", Action::Focus);
            assert_eq!(stage.shows(MISSING), field == "Password", "{place}");
            stage.act(field, Action::Focus);
            stage.write("!");
            stage.act("User name", Action::Focus);
            stage.input(Input::Composed("b"));
            let login = saved(&mut stage);
            assert_eq!(login.username, "b", "{place}");
            if field == "Name" {
                assert_eq!(login.name, "안녕!", "{place}");
            } else {
                assert_eq!(login.password.reveal(), "안!", "{place}");
            }
        }
    }
    let mut stage = composing("Name");
    stage.resize([980, 1200]);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Save");
    let (Command::Save { login, .. }, _) = stage.command() else {
        panic!("another command");
    };
    assert_eq!(login.name, "안녕");
}

#[test]
fn unfinished_text_of_an_input_method_never_comes_twice() {
    // The vault locks itself.
    let mut stage = composing("Name");
    stage.overview.borrow_mut().items = None;
    stage.pass(6000);
    assert!(stage.shows("Your vault is locked"));
    stage.overview.borrow_mut().items = Some(Vec::new());
    stage.activate("Unlock");
    stage.reply(Reply::Done);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Composed("녕"));
    assert_eq!(saved(&mut stage).name, "안녕");

    // A shown password goes away while the person is searching.
    let (summary, login) = login("example.com", "someone");
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Show: Password");
    stage.reply(Reply::Login(Box::new(login)));
    stage.act("Search", Action::Focus);
    stage.input(Input::Composing("안"));
    stage.pass(31_000);
    assert!(stage.shows("Password: hidden"));
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("안"));
    stage.write("!");
    stage.focus(false);
    stage.focus(true);
    assert_eq!(stage.focused().value(), Some("안!"));
}

#[test]
fn an_input_method_can_go_on_with_the_window() {
    let mut stage = composing("Name");
    stage.focus(false);
    // It's told to stop, or it would go on with the same word later.
    assert!(stage.view.text_at().is_none());
    stage.focus(true);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Composing("ㄱ"));
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("가"));
    // Too early for a password, which says so.
    stage.act("Password", Action::Focus);
    stage.focus(false);
    stage.focus(true);
    assert!(!stage.shows(MISSING));
    stage.input(Input::Composing("ㄴ"));
    assert!(stage.shows(MISSING));
    stage.pass(ABOVE_TIME_TO_READ);
    assert_eq!(saved(&mut stage).name, "안녕가");

    // What was for a question isn't missing here.
    let mut stage = composing("Name");
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("녕"));
    stage.act("Password", Action::Focus);
    let _answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Composing("ㄴ"));
    stage.click("Cancel");
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(!stage.shows(MISSING));

    // It goes on in the same field after a question, without what was for that one.
    let mut stage = composing("Name");
    let _answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(Input::Composing(""));
    stage.input(Input::Composing("ㄴ"));
    stage.hit(Key::Tab);
    stage.input(Input::Composing("니"));
    stage.click("Cancel");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("!");
    assert_eq!(stage.focused().value(), Some("안녕!"));
}

#[test]
fn a_password_says_so_if_an_input_method_goes_on_with_a_word_from_elsewhere() {
    let mut stage = composing("Name");
    stage.click("Password");
    stage.write("abc");
    assert!(!stage.shows(MISSING));
    stage.input(Input::Composing("니"));
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("니"));
    assert!(stage.shows(MISSING));
    let login = saved(&mut stage);
    assert_eq!([&login.name, login.password.reveal()], ["안녕", "abc"]);
}

#[test]
fn a_key_that_nobody_says_was_let_go_counts_when_it_is_pressed_again() {
    let mut stage = composing("Name");
    stage.act("Password", Action::Focus);
    stage.pass(ABOVE_TIME_TO_READ);
    let letter = Input::Key {
        which: 'a' as u32 | 0x100_0000,
        key: Some(Key::A),
        text: Some("a"),
        is_pressed: true,
        is_repeated: false,
    };
    stage.input(letter);
    stage.input(Input::Composing(""));
    stage.input(Input::Composing("é"));
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("é"));
    stage.hear(Message::Backups(Err(crate::Error::Refused("full"))));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.write("banana");
    assert_eq!(saved(&mut stage).password.reveal(), "aébanana");
}

#[test]
fn a_password_says_later_too_that_something_is_missing() {
    let lock = |stage: &mut Stage| {
        stage.overview.borrow_mut().items = None;
        stage.pass(6000);
        assert!(stage.shows("Your vault is locked"));
        // For nothing.
        stage.focus(false);
        stage.focus(true);
        stage.write("x");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.overview.borrow_mut().items = Some(Vec::new());
        stage.activate("Unlock");
        stage.reply(Reply::Done);
    };
    let close = |stage: &mut Stage| {
        stage.view.close_button(stage.now);
        stage.view.close_all();
        stage.focus(true);
        stage.hear(Message::Show);
    };
    let goes: [fn(&mut Stage); 4] = [
        lock,
        |stage| {
            stage.focus(false);
            stage.click("Name");
            stage.focus(true);
        },
        |stage| {
            stage.activate("Settings");
            stage.pass(ABOVE_TIME_TO_READ);
            stage.activate("Back");
        },
        close,
    ];
    for field in ["Name", "Password"] {
        for (place, go) in goes.into_iter().enumerate() {
            let mut stage = composing(field);
            go(&mut stage);
            stage.pass(ABOVE_TIME_TO_READ);
            assert!(stage.shows("Show: Password"));
            assert_eq!(stage.shows(MISSING), field == "Password", "{place}");
        }
    }

    // What was to be pasted never comes.
    let mut stage = composing("Password");
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("녕"));
    let number = ask_for_paste(&mut stage).unwrap();
    stage.view.close_button(stage.now);
    stage.view.close_all();
    stage.hear(Message::Pasted(number, Some("too late".into())));
    stage.focus(true);
    stage.hear(Message::Show);
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.shows(MISSING));
    assert_eq!(saved(&mut stage).password.reveal(), "안녕");

    // Not what was for a question, whether the window is behind it or closed.
    let mut stage = composing("Password");
    stage.input(Input::Composing(""));
    stage.input(Input::Composed("녕"));
    let _answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(ask_for_paste(&mut stage).is_some());
    stage.view.close_button(stage.now);
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.shows("Show: Password") && !stage.shows(MISSING));
    stage.view.close_button(stage.now);
    stage.view.close_all();
    stage.focus(true);
    let _answers = stage.ask(sign_in());
    stage.write("x");
    stage.hear(Message::Show);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("No");
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.shows("Show: Password") && !stage.shows(MISSING));

    // Not in another field with the same name.
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    let change = |stage: &mut Stage| {
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Change…");
        stage.pass(ABOVE_TIME_TO_READ);
    };
    change(&mut stage);
    stage.input(Input::Composing("ㄴ"));
    close(&mut stage);
    stage.pass(ABOVE_TIME_TO_READ);
    change(&mut stage);
    assert!(!stage.shows(MISSING));
}

/// With a saved password in the field, which has the keyboard.
fn replacing() -> Stage {
    let mut stage = composing("Password");
    stage.input(Input::Composing(""));
    stage.write("old");
    stage
}

fn hit_with(stage: &mut Stage, modifiers: Modifiers, key: Key) {
    stage.input(Input::Modifiers(modifiers));
    stage.hit(key);
    stage.input(Input::Modifiers(Modifiers::default()));
}

fn select_all(stage: &mut Stage) {
    hit_with(stage, Modifiers::COMMAND | Modifiers::CTRL, Key::A);
}

fn paste(stage: &mut Stage, text: &str) {
    if let Some(number) = ask_for_paste(stage) {
        stage.hear(Message::Pasted(number, Some(text.into())));
    }
}

#[test]
fn a_new_password_never_ends_up_behind_the_old_one() {
    // Another window, with the field clicked on or not, a question,
    // something that moves, and a key that does nothing here.
    let goes: [fn(&mut Stage); 6] = [
        |stage| {
            stage.focus(false);
            stage.focus(true);
        },
        |stage| {
            stage.focus(false);
            stage.click("Password");
            stage.focus(true);
        },
        |stage| {
            let _answers = stage.ask(sign_in());
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("No");
        },
        STILL_IN_FRONT[0],
        |stage| stage.hear(Message::Backups(Err(crate::Error::Refused("full")))),
        |stage| stage.hit(Key::Enter),
    ];
    for (place, go) in goes.into_iter().enumerate() {
        for wait in [0, 200, 400, 1000] {
            for is_selected_before in [true, false] {
                if place == 1 && is_selected_before {
                    // The click takes the selection back, as everywhere.
                    continue;
                }
                let case = format!("{place}, {wait}, {is_selected_before}");
                let mut stage = replacing();
                if is_selected_before {
                    select_all(&mut stage);
                }
                go(&mut stage);
                stage.pass(wait);
                if !is_selected_before {
                    select_all(&mut stage);
                    stage.pass(200);
                }
                paste(&mut stage, "new");
                stage.pass(ABOVE_TIME_TO_READ);
                let says_so = stage.shows(MISSING);
                let login = saved(&mut stage);
                let password = login.password.reveal();
                assert!(
                    password == "new" || says_so && password == "안old",
                    "{case}: {password}"
                );
                assert!(!says_so || ![1, 3, 5].contains(&place), "{case}");
            }
        }
    }
}

#[test]
fn a_field_that_was_just_chosen_takes_all_of_its_keys() {
    for name in ["User name", "Password"] {
        let mut stage = replacing();
        stage.act("User name", Action::Focus);
        stage.write("old");
        stage.focus(false);
        stage.click(name);
        stage.focus(true);
        select_all(&mut stage);
        stage.hit(Key::Delete);
        stage.write("new");
        stage.pass(ABOVE_TIME_TO_READ);
        let login = saved(&mut stage);
        let both = [login.username.as_str(), login.password.reveal()];
        let is_name = name == "User name";
        assert_eq!(
            both,
            if is_name {
                ["new", "안old"]
            } else {
                ["old", "new"]
            }
        );
    }

    // What was to take the place of it all never came.
    let mut stage = replacing();
    select_all(&mut stage);
    assert!(ask_for_paste(&mut stage).is_some());
    stage.write("!");
    assert!(stage.shows(MISSING));

    // A question got what was to correct it.
    let mut stage = replacing();
    let _answers = stage.ask(sign_in());
    stage.hit(Key::Backspace);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("No");
    assert!(stage.shows(MISSING));

    // A click or going elsewhere takes the selection back.
    let elsewhere: [fn(&mut Stage); 2] = [
        |stage| stage.click("Password"),
        |stage| {
            stage.act("User name", Action::Focus);
            stage.act("Password", Action::Focus);
        },
    ];
    for go in elsewhere {
        let mut stage = replacing();
        select_all(&mut stage);
        go(&mut stage);
        stage.write("!");
        assert_eq!(saved(&mut stage).password.reveal(), "안old!");
    }
}

#[test]
fn the_tab_key_counts_at_once_but_nothing_that_it_leads_to() {
    let mut stage = composing("Name");
    stage.input(Input::Composing(""));
    stage.focus(false);
    stage.click("User name");
    stage.focus(true);
    paste(&mut stage, "someone");
    stage.hit(Key::Tab);
    stage.write("made up");
    // From the password to its link, which waits.
    stage.hit(Key::Tab);
    stage.hit(Key::Space);
    stage.hit(Key::Enter);
    assert!(stage.shows("Show: Password"));
    stage.pass(ABOVE_TIME_TO_READ);
    let login = saved(&mut stage);
    let both = [login.username.as_str(), login.password.reveal()];
    assert_eq!(both, ["someone", "made up"]);
}

#[test]
fn nothing_goes_on_after_a_key_that_came_too_early() {
    let mut stage = replacing();
    stage.focus(false);
    stage.click("Password");
    stage.focus(true);
    stage.hit(Key::Enter);
    for _ in 0..4 {
        stage.pass(200);
        paste(&mut stage, "for what comes next");
    }
    assert!(stage.shows(MISSING));
    stage.pass(ABOVE_TIME_TO_READ);
    paste(&mut stage, "!");
    assert_eq!(saved(&mut stage).password.reveal(), "안old!");
}

#[test]
fn the_window_says_so_if_no_field_takes_what_is_typed() {
    const NOWHERE: &str = "Nothing took what you typed";
    let mut stage = replacing();
    stage.write("a");
    stage.act("User name", Action::Focus);
    stage.write("b");
    // Also if the field was scrolled away.
    stage.scroll_down();
    stage.write("c");
    assert!(!stage.shows(NOWHERE));
    for key in [Key::Home, Key::ArrowUp, Key::Space] {
        let hit = |stage: &mut Stage| {
            stage.act("Longer", Action::Focus);
            stage.input(Input::Key {
                which: key as u32,
                key: Some(key),
                text: (key == Key::Space).then_some(" "),
                is_pressed: true,
                is_repeated: false,
            });
            stage.key(key, false);
            assert!(!stage.shows(NOWHERE), "{key:?}");
        };
        hit(&mut stage);
        // Too early.
        stage.focus(false);
        stage.focus(true);
        hit(&mut stage);
        stage.pass(ABOVE_TIME_TO_READ);
    }
    stage.act("Show: Password", Action::Focus);
    stage.write("d");
    assert!(stage.shows(NOWHERE));
    // It comes in only once.
    stage.pass(1000);
    stage.write("e");
    stage.pass(3100);
    assert!(!stage.shows(NOWHERE));
    let login = saved(&mut stage);
    let both = [login.username.as_str(), login.password.reveal()];
    assert_eq!(both, ["bc", "안olda"]);

    for how in [
        |stage: &mut Stage| stage.input(Input::Composing("ㄴ")),
        |stage: &mut Stage| stage.input(Input::Composed("니")),
        |stage: &mut Stage| paste(stage, "x"),
    ] {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.act("Cancel", Action::Focus);
        how(&mut stage);
        assert!(stage.shows(NOWHERE));
    }
}

#[test]
fn a_click_counts_nowhere_until_the_mouse_moves_in_a_window_that_has_moved() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    stage.pass(ABOVE_TIME_TO_READ);
    let moves: [fn(&mut Stage); 2] = [
        |stage| stage.view.moved(stage.now),
        |stage| stage.view.resize(stage.size, 1.01, stage.now),
    ];
    for go in moves {
        stage.point_at("Sign in");
        go(&mut stage);
        stage.look();
        stage.pass(1200);
        stage.button(true);
        stage.button(false);
        assert!(answers.try_recv().is_err());
    }
    stage.view.moved(stage.now);
    stage.look();
    stage.click("Sign in");
    assert!(answers.try_recv().is_err());
    stage.pass(ABOVE_TIME_TO_READ);
    // It isn't there again if it's moved out of sight.
    stage.view.cover(true, stage.now);
    stage.view.moved(stage.now);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Sign in");
    assert!(answers.try_recv().is_err());
    stage.view.cover(false, stage.now);
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Sign in");
    assert!(answers.try_recv().is_ok());
}

#[test]
fn what_moves_up_when_a_password_hides_itself_takes_no_clicks_at_first() {
    let long = "made up ".repeat(12);
    let mut stage = composing("Name");
    stage.input(Input::Composing(""));
    stage.act("Password", Action::Focus);
    paste(&mut stage, &long);
    let before = stage.place("Make a random one");
    stage.activate("Show: Password");
    assert!(stage.shows("Hide: Password"));
    stage.pass(29_500);
    assert!(stage.shows("Hide: Password"));
    let below = stage.place("Make a random one");
    assert!(below.top() > before.top());
    while !stage.shows("Show: Password") {
        stage.pass(20);
    }
    // What is typed goes on.
    stage.act("Name", Action::Focus);
    stage.write("!");
    stage.pass(100);
    stage.click("Make a random one");
    stage.pass(ABOVE_TIME_TO_READ);
    let edited = saved(&mut stage);
    assert_eq!([&edited.name, edited.password.reveal()], ["안!", &long]);

    // Nothing has moved on a new page.
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.click("Show: Password");
    assert!(stage.shows("Hide: Password"));

    // The same where it's only read.
    let (summary, mut login) = login("example.com", "someone");
    login.password = long.as_str().into();
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Show: Password");
    stage.reply(Reply::Login(Box::new(login)));
    while !stage.shows("Password: hidden") {
        stage.pass(20);
    }
    stage.click("Delete…");
    assert!(!stage.shows("Keep it"));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Delete…");
    assert!(stage.shows("Keep it"));
}

#[test]
fn a_question_takes_no_clicks_at_first_when_its_password_hides_itself() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(unlock());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Show: Master password");
    stage.act("Master password", Action::Focus);
    stage.write(&"made up ".repeat(20));
    stage.pass(ABOVE_TIME_TO_READ);
    let before = stage.place("Cancel");
    while !stage.shows("Show: Master password") {
        stage.pass(20);
    }
    assert!(stage.place("Cancel").top() < before.top());
    stage.click("Cancel");
    assert!(answers.try_recv().is_err());
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Cancel");
    assert!(matches!(answers.try_recv(), Ok(Answer::No)));
}

#[test]
fn a_covered_window_stays_covered_when_a_password_hides_itself() {
    let mut stage = replacing();
    stage.write(&"made up ".repeat(12));
    stage.activate("Show: Password");
    stage.pass(ABOVE_TIME_TO_READ);
    // It may still have the keyboard.
    stage.view.cover(true, stage.now);
    stage.pass(31_000);
    assert!(stage.shows("Show: Password"));
    stage.view.wants_front = false;
    stage.hear(Message::Show);
    assert!(stage.view.wants_front);
}

#[test]
fn a_click_reaches_what_was_there_when_something_is_missing() {
    let waits: [fn(&mut Stage); 2] = [
        |stage| assert!(ask_for_paste(stage).is_some()),
        |stage| stage.input(Input::Composing("n")),
    ];
    for wait in waits {
        for name in ["Make a random one", "+ Add another address", "Address 1"] {
            let mut stage = replacing();
            stage.pass(ABOVE_TIME_TO_READ);
            wait(&mut stage);
            // At its upper edge.
            let at = stage.place(name).center_top() + egui::vec2(0.0, 2.0);
            stage.input(Input::PointerMoved(at));
            stage.button(true);
            stage.pass(100);
            stage.button(false);
            stage.write("example.com");
            stage.pass(ABOVE_TIME_TO_READ);
            match name {
                "Make a random one" => assert!(!stage.shows(MISSING)),
                "Address 1" => {
                    assert!(stage.shows(MISSING));
                    let login = saved(&mut stage);
                    assert_eq!(login.password.reveal(), "안old");
                    assert_eq!(login.addresses[0].url, "https://example.com");
                }
                _ => assert!(stage.shows("Address 2") && stage.shows(MISSING)),
            }
        }
    }
}

#[test]
fn a_paste_that_never_comes_is_missed_whatever_ended_it() {
    let mut stage = replacing();
    stage.focus(false);
    stage.click("Password");
    stage.focus(true);
    // Nothing moves, which would draw it by chance.
    stage.view.set_still(true, stage.now);
    stage.pass(200);
    assert!(ask_for_paste(&mut stage).is_some());
    // Too early to do anything else.
    stage.hit(Key::Enter);
    stage.pass(20);
    assert!(stage.shows(MISSING));
}

#[test]
fn only_a_picture_of_what_is_there_now_starts_the_time() {
    for (is_last, wait, counts) in [(false, 2_000, false), (true, 400, false), (true, 600, true)] {
        let mut stage = Stage::new(overview(None));
        let (answer, answers) = sync_channel(1);
        let what = sign_in();
        let now = stage.now;
        // The display hangs, so nothing says yet that this is on it.
        assert!(stage.view.hear(Message::Ask(Ask { what, answer }), now));
        let first = stage.view.unseen().unwrap();
        stage.view.moved(now);
        let last = stage.view.unseen().unwrap();
        let shown = if is_last { last } else { first };
        assert!(stage.view.hear(Message::Shown(shown), now));
        assert_eq!(stage.view.unseen().is_none(), is_last);
        for milliseconds in [wait, wait + 20] {
            stage.view.wake(now + Duration::from_millis(milliseconds));
        }
        stage.view.input(down(Key::Escape, false), now);
        assert_eq!(answers.try_recv().is_ok(), counts, "{is_last} {wait}");
    }
}

/// The display may still have to answer for the window before this one.
#[test]
fn an_answer_for_a_window_that_was_closed_doesnt_count_for_the_next() {
    let mut stage = Stage::new(overview(None));
    let now = stage.now;
    let open = |stage: &mut Stage| {
        let (answer, answers) = sync_channel(1);
        let what = sign_in();
        stage.view.hear(Message::Ask(Ask { what, answer }), now);
        stage.view.focus(true, now);
        answers
    };
    let _first = open(&mut stage);
    let old = stage.view.unseen().unwrap();
    stage.view.close_all();
    let _second = open(&mut stage);
    for _ in 0..20 {
        stage.view.hear(Message::Shown(old), now);
        assert!(stage.view.unseen().is_some());
        stage.view.moved(now);
    }
}

#[test]
fn an_accent_without_its_letter_stays_in_its_field() {
    type Go = fn(&mut Stage);
    const ACCENT: Input<'static> = Input::Accent { is_waiting: true };
    let goes: [(&str, Go); 8] = [
        ("Tab", |stage| stage.hit(Key::Tab)),
        ("Shift and Tab", |stage| {
            hit_with(stage, Modifiers::SHIFT, Key::Tab);
        }),
        ("click", |stage| stage.click("User name")),
        ("question", |stage| {
            let _answers = stage.ask(sign_in());
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("No");
        }),
        ("window", |stage| {
            stage.focus(false);
            stage.focus(true);
        }),
        ("lock", |stage| {
            stage.overview.borrow_mut().items = None;
            stage.pass(6000);
            assert!(stage.view.drops_accent);
            stage.overview.borrow_mut().items = Some(Vec::new());
            stage.activate("Unlock");
            stage.reply(Reply::Done);
        }),
        ("closed", |stage| {
            stage.view.close_button(stage.now);
            stage.view.close_all();
            stage.focus(true);
            stage.hear(Message::Show);
        }),
        // X11 drops both.
        ("wrong letter", |stage| {
            stage.input(Input::Accent { is_waiting: false });
        }),
    ];
    for (name, go) in goes {
        let mut stage = replacing();
        stage.input(ACCENT);
        assert!(!stage.view.drops_accent && !stage.shows(MISSING), "{name}");
        go(&mut stage);
        assert!(stage.view.drops_accent, "{name}");
        stage.pass(ABOVE_TIME_TO_READ);
        assert!(stage.shows(MISSING), "{name}");
    }

    // Enter would send it off without the accent.
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.click("Change…");
    stage.write("made up");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.input(ACCENT);
    stage.hit(Key::Enter);
    assert!(stage.shows(MISSING));
    assert_eq!(stage.focused().label(), Some("Your master password now"));

    // With its letter, it's one like any other, also if the window moves meanwhile.
    let mut stage = replacing();
    stage.input(ACCENT);
    stage.view.moved(stage.now);
    stage.write("é");
    stage.hit(Key::Tab);
    assert!(!stage.view.drops_accent && !stage.shows(MISSING));
    assert_eq!(saved(&mut stage).password.reveal(), "안oldé");

    // It counts when letters do.
    let mut stage = replacing();
    stage.focus(false);
    stage.focus(true);
    stage.input(ACCENT);
    assert!(stage.view.drops_accent && stage.shows(MISSING));
}

#[test]
fn nothing_incomplete_is_saved_before_the_person_can_see_that() {
    let unfinished: [fn(&mut Stage); 3] = [
        |stage| stage.input(Input::Accent { is_waiting: true }),
        |stage| stage.input(Input::Composing("n")),
        |stage| assert!(ask_for_paste(stage).is_some()),
    ];
    let saves: [fn(&mut Stage); 2] = [|stage| stage.click("Save"), |stage| stage.activate("Save")];
    for (place, begin) in unfinished.into_iter().enumerate() {
        for save in saves {
            let mut stage = replacing();
            stage.resize([980, 1000]);
            stage.pass(ABOVE_TIME_TO_READ);
            begin(&mut stage);
            save(&mut stage);
            stage.pass(100);
            // Somebody may click twice.
            stage.click("Save");
            assert!(!stage.has_command() && stage.shows(MISSING), "{place}");
            // Then it's what they want.
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("Save");
            assert!(stage.has_command(), "{place}");
        }
        for by_click in [true, false] {
            let mut stage = Stage::opened(overview(Some(Vec::new())));
            stage.resize([980, 1000]);
            stage.activate("Settings");
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("Change…");
            stage.pass(ABOVE_TIME_TO_READ);
            stage.write("made up");
            for field in ["New master password", "Type it again"] {
                stage.act(field, Action::Focus);
                stage.write("six quite made up words here");
            }
            begin(&mut stage);
            if by_click {
                stage.click("Continue");
            } else {
                stage.hit(Key::Enter);
            }
            stage.pass(100);
            // Only a click ends what an input method is working on.
            let is_missing = by_click || place != 1;
            assert!(!stage.has_command(), "{place}");
            assert_eq!(stage.shows(MISSING), is_missing, "{place}");
            stage.pass(ABOVE_TIME_TO_READ);
            stage.input(Input::Composing(""));
            stage.click("Continue");
            assert!(stage.has_command(), "{place}");
        }
    }
}

/// Other fields show what is there, but not in time for a click that comes right after.
#[test]
fn nothing_is_saved_while_a_field_waits_for_the_clipboard() {
    for field in ["Name", "User name", "Address 1", "Note"] {
        let mut stage = replacing();
        stage.resize([980, 1000]);
        stage.act(field, Action::Focus);
        stage.pass(ABOVE_TIME_TO_READ);
        let number = ask_for_paste(&mut stage).unwrap();
        stage.click("Save");
        stage.hear(Message::Pasted(number, Some("late".into())));
        assert!(!stage.has_command() && stage.shows(LOST_PASTE), "{field}");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Save");
        assert!(stage.has_command(), "{field}");
    }
}

/// The Tab key goes on to the buttons before anybody could read that something is missing.
#[test]
fn keys_press_no_button_before_a_lost_paste_could_be_read() {
    let ways: [fn(&mut Stage); 2] = [
        |stage| stage.hit(Key::Tab),
        |stage| {
            stage.activate("Save");
            stage.act("Save", Action::Focus);
        },
    ];
    let keys = [&[Key::Enter][..], &[Key::Space], &[Key::Enter; 2]];
    let cases = keys.map(|keys| ["Save", "Cancel"].map(|button| (keys, button)));
    for (keys, button) in cases.into_iter().flatten() {
        for (place, to_save) in ways.into_iter().enumerate() {
            let case = format!("{keys:?}, {button}, {place}");
            let mut stage = replacing();
            stage.resize([980, 1000]);
            stage.act("Note", Action::Focus);
            stage.pass(ABOVE_TIME_TO_READ);
            ask_for_paste(&mut stage).unwrap();
            to_save(&mut stage);
            if button == "Cancel" {
                stage.hit(Key::Tab);
            }
            for key in keys {
                stage.hit(*key);
                stage.pass(100);
            }
            assert!(!stage.has_command(), "{case}: saved");
            assert!(stage.shows("pasted is missing"), "{case}: not told");
            assert_eq!(stage.focused().label(), Some(button), "{case}");
            // Then it's what they want.
            stage.pass(ABOVE_TIME_TO_READ);
            stage.hit(keys[0]);
            stage.pass(100);
            assert_eq!(stage.has_command(), button == "Save", "{case}");
            assert_eq!(stage.shows("Where to use it"), button == "Save", "{case}");
        }
    }
}

#[test]
fn keys_press_no_button_before_anybody_could_read_that_a_secret_is_incomplete() {
    let losses: [fn(&mut Stage); 3] = [
        |stage| stage.input(Input::Accent { is_waiting: true }),
        |stage| stage.input(Input::Composing("n")),
        |stage| assert!(ask_for_paste(stage).is_some()),
    ];
    for (place, lose) in losses.into_iter().enumerate() {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Change…");
        stage.pass(ABOVE_TIME_TO_READ);
        for text in ["the one from now", GOOD_PASSWORD] {
            stage.write(text);
            stage.hit(Key::Enter);
        }
        stage.write(GOOD_PASSWORD);
        lose(&mut stage);
        stage.act("Continue", Action::Focus);
        stage.hit(Key::Enter);
        stage.pass(100);
        assert!(!stage.has_command(), "{place}: sent");
        assert!(stage.shows(MISSING), "{place}: not told");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.hit(Key::Enter);
        assert!(stage.has_command(), "{place}");
    }
}

/// A question, or a clipboard that has nothing to paste.
#[test]
fn a_paste_that_brings_nothing_is_missed_in_each_field() {
    let ends: [fn(&mut Stage, u64); 2] = [
        |stage, number| stage.hear(Message::Pasted(number, None)),
        |stage, _| {
            let _answers = stage.ask(sign_in());
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("No");
        },
    ];
    for field in ["Password", "Name", "User name", "Address 1", "Note"] {
        for end in ends {
            let mut stage = replacing();
            stage.resize([980, 1000]);
            stage.act(field, Action::Focus);
            stage.pass(ABOVE_TIME_TO_READ);
            select_all(&mut stage);
            let number = ask_for_paste(&mut stage).unwrap();
            end(&mut stage, number);
            stage.pass(20);
            let missing = if field == "Password" {
                MISSING
            } else {
                LOST_PASTE
            };
            assert!(stage.shows(missing), "{field}");
            // They haven't read that yet.
            stage.click("Save");
            assert!(!stage.has_command(), "{field}");
            stage.pass(ABOVE_TIME_TO_READ);
            stage.click("Save");
            assert!(stage.has_command(), "{field}");
        }
    }
}

#[test]
fn a_paste_that_comes_too_early_is_missed_too() {
    let mut stage = replacing();
    stage.resize([980, 1000]);
    stage.act("Note", Action::Focus);
    stage.focus(false);
    stage.focus(true);
    assert!(ask_for_paste(&mut stage).is_none());
    assert!(stage.shows(LOST_PASTE));
}

#[test]
fn a_login_no_longer_misses_what_was_pasted_again() {
    let mut stage = replacing();
    stage.act("Note", Action::Focus);
    let number = ask_for_paste(&mut stage).unwrap();
    stage.hear(Message::Pasted(number, None));
    assert!(stage.shows(LOST_PASTE));
    paste(&mut stage, "a note");
    stage.pass(20);
    assert!(!stage.shows(LOST_PASTE));
}

#[test]
fn a_login_that_waits_misses_nothing_that_was_pasted_elsewhere() {
    let mut stage = replacing();
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Import…");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.act("Another file", Action::Focus);
    let number = ask_for_paste(&mut stage).unwrap();
    stage.hear(Message::Pasted(number, None));
    for _ in 0..2 {
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate("Back");
    }
    stage.pass(ABOVE_TIME_TO_READ);
    assert!(stage.shows("Where to use it"));
    assert!(!stage.shows(LOST_PASTE));
}

/// The password says so itself, and the page does for the note.
#[test]
fn a_lost_paste_is_missed_once_after_a_lock() {
    for (field, own, other) in [
        ("Password", MISSING, LOST_PASTE),
        ("Note", LOST_PASTE, MISSING),
    ] {
        let mut stage = replacing();
        stage.act(field, Action::Focus);
        ask_for_paste(&mut stage).unwrap();
        stage.overview.borrow_mut().items = None;
        stage.pass(6000);
        assert!(stage.shows("Your vault is locked"));
        stage.overview.borrow_mut().items = Some(Vec::new());
        stage.activate("Unlock");
        stage.reply(Reply::Done);
        assert!(stage.shows(own) && !stage.shows(other), "{field}");
    }
}

#[test]
fn a_key_changes_nothing_about_what_a_click_would_cut_off() {
    let mut stage = replacing();
    stage.resize([980, 1000]);
    stage.pass(ABOVE_TIME_TO_READ);
    ask_for_paste(&mut stage).unwrap();
    let button = egui::PointerButton::Primary;
    let at = stage.place("Save").center();
    stage.input(Input::PointerMoved(at));
    stage.input(Input::Button {
        button,
        is_pressed: true,
    });
    stage.hit(Key::F1);
    stage.input(Input::Button {
        button,
        is_pressed: false,
    });
    assert!(!stage.has_command());
}

#[test]
fn an_early_click_chooses_the_next_field_whatever_the_last_one_waits_for() {
    let unfinished: [fn(&mut Stage); 3] = [
        |stage| stage.input(Input::Accent { is_waiting: true }),
        |stage| stage.input(Input::Composing("n")),
        |stage| assert!(ask_for_paste(stage).is_some()),
    ];
    for (place, begin) in unfinished.into_iter().enumerate() {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Change…");
        stage.act("New master password", Action::Focus);
        begin(&mut stage);
        stage.click("Type it again");
        assert!(stage.shows(MISSING), "{place}");
        assert_eq!(stage.focused().label(), Some("Type it again"), "{place}");
    }
}

#[test]
fn an_accent_can_be_taken_back_and_is_none_with_ctrl() {
    let mut stage = replacing();
    stage.input(Input::Accent { is_waiting: true });
    stage.hit(Key::Backspace);
    assert!(stage.view.drops_accent && !stage.shows(MISSING));
    assert_eq!(saved(&mut stage).password.reveal(), "안old");

    let mut stage = replacing();
    stage.input(Input::Modifiers(Modifiers::COMMAND | Modifiers::CTRL));
    stage.input(Input::Accent { is_waiting: true });
    assert!(stage.view.drops_accent && !stage.shows(MISSING));
}

/// The system's side makes sure that no older picture stays anywhere then.
#[test]
fn the_view_says_when_a_secret_has_left_the_picture() {
    type Go = fn(&mut Stage);
    let hides: [(&str, Go); 5] = [
        ("Hide", |stage| stage.activate("Hide: Password")),
        ("time", |stage| stage.pass(31_000)),
        ("another window", |stage| stage.focus(false)),
        ("time behind a question", |stage| {
            let _answers = stage.ask(sign_in());
            stage.pass(31_000);
        }),
        ("another page", |stage| stage.activate("Settings")),
    ];
    for (name, hide) in hides {
        let mut read = with_password_shown("made-up");
        read.pass(ABOVE_TIME_TO_READ);
        let mut edited = replacing();
        edited.activate("Show: Password");
        for stage in [&mut read, &mut edited] {
            assert!(stage.view.secrets() >= 7, "{name}");
            hide(stage);
            assert_eq!(stage.view.secrets(), 0, "{name}");
        }
        // The list of logins goes too.
        read.view.is_other = false;
        read.overview.borrow_mut().items = None;
        read.pass(6000);
        assert!(read.view.is_other || name == "another page", "{name}");
    }

    // The next one may be longer.
    let (summary, mut login) = login("example.com", "someone");
    login.note = "longer than the password".into();
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Show: Password");
    stage.reply(Reply::Login(Box::new(login)));
    stage.pass(ABOVE_TIME_TO_READ);
    stage.view.is_other = false;
    stage.activate("Show: Note");
    assert!(stage.view.secrets() > 0 && stage.view.is_other);
    stage.view.cover(true, stage.now);
    assert_eq!(stage.view.secrets(), 0);

    // A note that is being edited goes through another field.
    let mut stage = replacing();
    stage.act("Note", Action::Focus);
    stage.write("made up");
    assert_eq!(stage.view.secrets(), 7);
}

#[test]
fn a_shown_secret_that_is_replaced_by_a_longer_one_is_gone_too() {
    let replaces: [fn(&mut Stage); 6] = [
        |stage| stage.activate("Make a random one"),
        |stage| {
            select_all(stage);
            paste(stage, "a longer one");
        },
        |stage| {
            // Maybe before there is another picture.
            stage.hit(Key::Backspace);
            stage.write("x");
        },
        |stage| {
            stage.act("Note", Action::Focus);
            stage.write("old");
            stage.view.is_other = false;
            select_all(stage);
            paste(stage, "a longer one");
        },
        |stage| {
            // Without a picture in between.
            stage.activate("Hide: Password");
            stage.write("er");
            stage.activate("Show: Password");
        },
        |stage| stage.write("er"),
    ];
    for (place, replace) in replaces.into_iter().enumerate() {
        let mut stage = replacing();
        stage.activate("Show: Password");
        stage.pass(ABOVE_TIME_TO_READ);
        let before = stage.view.secrets();
        stage.view.is_other = false;
        replace(&mut stage);
        assert!(stage.view.secrets() >= before, "{place}");
        // The last one only adds something.
        assert_eq!(stage.view.is_other, place < 5, "{place}");
    }
}

/// The next one may be as long, or longer.
#[test]
fn a_suggestion_is_gone_when_there_is_another_one() {
    let mut stage = Stage::opened(Overview {
        exists: false,
        ..overview(None)
    });
    stage.activate("Create my vault");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.view.is_other = false;
    stage.activate("Show me another one");
    assert!(stage.view.is_other);
}

#[test]
fn after_a_click_on_a_field_text_counts_at_once() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.act("User name", Action::Focus);
    stage.write("a");
    stage.focus(false);
    // Also on the field that had the keyboard before.
    for name in ["User name", "Name"] {
        stage.click(name);
        stage.focus(true);
        stage.write("my shox");
        stage.hit(Key::Backspace);
        stage.write("p");
        stage.focus(false);
    }
    // Beside a field nothing was chosen.
    stage.click("Where to use it");
    stage.focus(true);
    stage.write("too early");
    stage.pass(ABOVE_TIME_TO_READ);
    let login = saved(&mut stage);
    assert_eq!([&login.name, &login.username], ["my shop", "amy shop"]);
}

#[test]
fn a_word_that_was_canceled_takes_nothing_along() {
    let cancel = |stage: &mut Stage| stage.input(Input::Composing(""));
    let click = |stage: &mut Stage| stage.click("User name");
    for is_canceled_first in [true, false] {
        let mut stage = composing("Name");
        if is_canceled_first {
            cancel(&mut stage);
            click(&mut stage);
        } else {
            click(&mut stage);
            cancel(&mut stage);
        }
        stage.input(Input::Composing("h"));
        stage.input(Input::Composing(""));
        stage.input(Input::Composed("好"));
        let login = saved(&mut stage);
        let name = if is_canceled_first { "안" } else { "안녕" };
        assert_eq!([&login.name, &login.username], [name, "好"]);
    }
    let mut stage = composing("Password");
    cancel(&mut stage);
    stage.focus(false);
    stage.focus(true);
    assert!(!stage.shows(MISSING));
}

#[test]
fn a_held_key_never_answers_the_next_question() {
    let holds_on: [fn(&mut Stage); 3] = [STILL_IN_FRONT[0], STILL_IN_FRONT[1], |stage| {
        stage.key(Key::X, false)
    }];
    for hold_on in holds_on {
        let mut stage = importing();
        stage.act("Yes, use it there too", Action::Focus);
        stage.input(down(Key::Enter, false));
        assert!(stage.shows("Question 2 of 3"));
        stage.act("Yes, use it there too", Action::Focus);
        stage.pass(ABOVE_TIME_TO_READ);
        hold_on(&mut stage);
        stage.input(down(Key::Enter, true));
        assert!(stage.shows("Question 2 of 3"));

        // The same with questions of the browser.
        let mut stage = Stage::new(overview(None));
        let first = stage.ask(unlock());
        stage.pass(ABOVE_TIME_TO_READ);
        stage.write("a");
        hold_on(&mut stage);
        stage.input(down(Key::Enter, false));
        assert!(first.try_recv().is_ok());
        let second = stage.ask(unlock());
        stage.pass(ABOVE_TIME_TO_READ);
        stage.write("b");
        hold_on(&mut stage);
        stage.input(down(Key::Enter, true));
        assert!(second.try_recv().is_err());
        stage.key(Key::Enter, false);
        stage.hit(Key::Enter);
        assert!(second.try_recv().is_ok());
    }
}

#[test]
fn a_held_key_goes_on_with_what_it_began() {
    for change in STILL_IN_FRONT {
        let mut stage = composing("Name");
        stage.act("User name", Action::Focus);
        stage.write("abc");
        stage.input(down(Key::Backspace, false));
        change(&mut stage);
        stage.input(down(Key::Backspace, true));
        assert_eq!(stage.focused().value(), Some("a"));
        // It was let go over another window, which nobody says.
        stage.focus(false);
        stage.focus(true);
        stage.pass(ABOVE_TIME_TO_READ);
        stage.input(down(Key::Backspace, false));
        assert_ne!(stage.focused().value(), Some("a"));
    }
}

#[test]
fn a_key_that_was_pressed_too_early_does_nothing_until_it_is_pressed_again() {
    for change in STILL_IN_FRONT {
        let (summary, _) = login("example.com", "someone");
        let mut stage = Stage::opened(overview(Some(vec![summary])));
        stage.activate("example.com, someone");
        stage.activate("Delete…");
        stage.act("Delete", Action::Focus);
        stage.input(down(Key::Enter, false));
        stage.pass(ABOVE_TIME_TO_READ);
        change(&mut stage);
        stage.input(down(Key::Enter, true));
        assert!(!stage.has_command());
        stage.key(Key::Enter, false);
        stage.pass(ABOVE_TIME_TO_READ);
        stage.input(down(Key::Enter, false));
        assert!(stage.has_command());
    }
}

#[test]
fn letting_go_of_the_mouse_is_never_missed() {
    let changes: [fn(&mut Stage); 4] = [
        |stage| {
            stage.focus(false);
            stage.focus(true);
        },
        STILL_IN_FRONT[0],
        STILL_IN_FRONT[1],
        |stage| stage.hear(Message::Backups(Err(crate::Error::Refused("full")))),
    ];
    for change in changes {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.act("Name", Action::Focus);
        stage.write("abcdefghijklmnop");
        let place = stage.place("Name");
        stage.input(Input::PointerMoved(
            place.left_center() + egui::vec2(20.0, 0.0),
        ));
        stage.button(true);
        change(&mut stage);
        stage.button(false);
        stage.pass(ABOVE_TIME_TO_READ);
        stage.point_at("Name");
        stage.write("Z");
        stage.activate("Save");
        let (Command::Save { login, .. }, _) = stage.command() else {
            panic!("another command");
        };
        assert_eq!(login.name.len(), 17, "{}", login.name);
    }
}

#[test]
fn a_window_behind_another_one_can_be_scrolled() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.pass(ABOVE_TIME_TO_READ);
    stage.point_at("Import");
    let before = stage.place("Import").top();
    stage.focus(false);
    stage.scroll_down();
    assert!(stage.place("Import").top() < before);
}

#[test]
fn clicks_that_come_too_soon_start_the_time_again() {
    let mut stage = Stage::new(overview(None));
    let answers = stage.ask(sign_in());
    stage.point_at("Sign in");
    for _ in 0..10 {
        stage.pass(200);
        stage.button(true);
        stage.button(false);
    }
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
    // The caret is still on its way.
    stage.pass(300);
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
fn what_kept_the_vault_closed_goes_once_it_opens() {
    let mut stage = Stage::opened(overview(None));
    let odd = || crate::Error::Refused("the vault file is odd");
    stage.activate("Unlock");
    stage.reply(Reply::Failed(odd()));
    stage.hear(Message::Backups(Err(crate::Error::Refused("full"))));
    stage.hear(Message::Backups(Ok(crate::setup::Notices {
        sign_ins_do_not_fit: true,
        vault_is_missing: true,
        not_usable: Some(odd()),
        ..Default::default()
    })));
    let closed = [
        "Your vault couldn't be unlocked. The vault file is odd.",
        "Something is wrong with your vault. The vault file is odd.",
        "The vault file is missing.",
    ];
    // A check of the backups doesn't need the vault file.
    stage.hear(Message::Backups(Ok(crate::setup::Notices::default())));
    assert!(closed.iter().all(|it| stage.shows(it)));
    stage.hear(Message::Backups(Ok(crate::setup::Notices {
        has_opened: true,
        ..Default::default()
    })));
    assert!(!closed.iter().any(|it| stage.shows(it)));
    // Nothing has changed about these.
    assert!(stage.shows("There is no new backup of your vault."));
    assert!(stage.shows("Your saved sign-ins don't fit this vault"));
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
        sign_ins_do_not_fit: true,
        sign_ins_are_unreadable: true,
        device_does_not_fit: true,
        not_usable: Some(crate::Error::Refused("the vault file is odd")),
        ..Default::default()
    })));
    for text in [
        "There is no new backup of your vault.",
        "fit your recovery code, but don't seem to be from this vault: phone.",
        "an older recovery code of yours, but don't seem to be from this vault: older.",
        "can't be read, so nobody can tell whether an older recovery code opens them: notes.txt.",
        "These backups have something that is missing in your vault: newer (made on",
        "passwords.csv in the folder /somewhere.",
        "Your saved sign-ins don't fit this vault",
        "The file with your saved sign-ins can't be read",
        "only your recovery code would open it.",
        "Something is wrong with your vault. The vault file is odd.",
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
    assert!(
        stage.shows("It isn't deleted yet.")
            && stage.shows("another vault: phone in the folder /somewhere.")
    );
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
    let lost = [("old bank", false), ("old shop", true)].map(|(name, other_stays)| LastCopy {
        about: login(name, "sam").0.about,
        other_stays,
    });
    let is_first = |command: &Command| {
        matches!(command, Command::Delete { also_from_backups, although_last_copies, .. }
            if *also_from_backups && !although_last_copies)
    };
    assert!(is_first(&stage.reply(Reply::LastCopies(lost.into()))));
    assert!(stage.shows("old bank, sam"));
    assert!(stage.shows("old shop, sam: another version of it stays"));
    // Not with a double click on the button that was there before.
    stage.activate("Delete anyway");
    assert!(!stage.has_command());
    // Only while those backups would go.
    stage.pass(ABOVE_TIME_TO_READ);
    stage.activate("Also remove it from all backups");
    assert!(!stage.shows("old bank, sam"));
    stage.activate("Also remove it from all backups");
    assert!(stage.shows("old bank, sam"));
    stage.activate("Delete anyway");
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

/// Otherwise one check would show two logins: this one and any other.
#[test]
fn the_vault_hears_which_login_comes_back_after_a_lock() {
    let (summary, login) = login("example.com", "someone");
    let id = summary.id;
    let mut stage = Stage::opened(overview(Some(vec![summary])));
    stage.activate("example.com, someone");
    stage.activate("Edit");
    stage.reply(Reply::Login(Box::new(login)));
    stage.pass(ABOVE_TIME_TO_READ);
    let items = stage.overview.borrow_mut().items.take();
    stage.pass(6000);
    assert!(stage.shows("Your vault is locked"));
    assert!(!stage.has_command());
    stage.overview.borrow_mut().items = items;
    stage.activate("Unlock");
    stage.reply(Reply::Done);
    stage.pass(100);
    assert!(matches!(stage.command().0, Command::Shown(shown) if shown == id));
}

/// The restored vault may be somebody else's.
#[test]
fn a_login_that_is_edited_does_not_get_into_another_vault() {
    for is_restored in [true, false] {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.act("Name", Action::Focus);
        stage.write("My shop");
        stage.overview.borrow_mut().items = None;
        stage.pass(6000);
        stage.activate("Forgot your master password? Restore a backup");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.input(Input::Dropped("/somewhere/a.rbvault".into()));
        stage.pass(ABOVE_TIME_TO_READ);
        let code = crate::recovery::RecoveryCode::generate();
        stage.input(Input::Paste(code.words().reveal().into()));
        stage.hit(Key::Enter);
        assert!(stage.shows("Choose a new master password"));
        assert!(stage.shows("this deletes what you have typed there"));
        for _ in 0..2 {
            stage.write(GOOD_PASSWORD);
            stage.pass(ABOVE_TIME_TO_READ);
            stage.hit(Key::Enter);
        }
        let reply = if is_restored {
            stage.overview.borrow_mut().items = Some(Vec::new());
            Reply::Restored {
                backup: crate::backup::Backup {
                    path: "/somewhere/a.rbvault".into(),
                    made: 1_790_000_000,
                    number: 1,
                    is_renamed: false,
                    salt: Default::default(),
                    line: Default::default(),
                },
                other_backups: Vec::new(),
                of_unknown_codes: Vec::new(),
            }
        } else {
            Reply::Failed(crate::Error::WrongKey)
        };
        assert!(matches!(stage.reply(reply), Command::Restore { .. }));
        stage.view.close_button(stage.now);
        stage.view.close_all();
        stage.overview.borrow_mut().items = Some(Vec::new());
        stage.focus(true);
        stage.hear(Message::Show);
        stage.pass(ABOVE_TIME_TO_READ);
        assert_eq!(stage.shows("My shop"), !is_restored);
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
fn a_passkey_for_more_than_the_page_says_so() {
    for (wider, is_said) in [(None, false), (Some(shown("whole.example")), true)] {
        let create = Question::CreatePasskey {
            page: shown("page.example"),
            wider: wider.clone(),
            user_name: Name::new("someone"),
            replaces: None,
        };
        let sign = Question::SignWithPasskey {
            page: shown("page.example"),
            wider,
            user_name: Name::new("someone"),
        };
        for question in [create, sign] {
            let mut stage = Stage::new(overview(None));
            let _answers = stage.ask(What::Agree(question));
            assert_eq!(stage.shows("The passkey is for all of"), is_said);
            assert_eq!(stage.shows("whole.example"), is_said);
        }
    }
}

#[test]
fn other_letters_look_different() {
    let picture = |name: &str| {
        let mut stage = Stage::new(overview(None));
        let _answers = stage.ask(What::Agree(Question::SignWithPasskey {
            page: shown("example.com"),
            wider: None,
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
fn words_for_the_paper_are_new_each_time_they_are_shown() {
    let mut stage = checking_the_paper();
    let mut last = Vec::new();
    for steps in [
        &["Back"][..],
        &["I have written them down", "Back"],
        &["Back", "Continue"],
    ] {
        for step in steps {
            stage.activate(step);
            stage.pass(ABOVE_TIME_TO_READ);
        }
        assert!(stage.shows("These are new words."));
        let words = stage.pixels();
        assert!(words != last, "{steps:?}");
        // But they stay while the person writes them down.
        stage.focus(false);
        stage.pass(60_000);
        stage.focus(true);
        stage.pass(60_000);
        last = stage.pixels();
        assert!(words == last, "{steps:?}");
    }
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
    stage.pass(ABOVE_TIME_TO_READ);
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
        stage.pass(ABOVE_TIME_TO_READ);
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
    assert!(stage.shows("you have to sign in to your websites again"));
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

    // Also while the window changes.
    for change in STILL_IN_FRONT {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Change…");
        change(&mut stage);
        stage.write("the one from now");
        stage.pass(ABOVE_TIME_TO_READ);
        for text in ["", GOOD_PASSWORD, GOOD_PASSWORD] {
            stage.write(text);
            stage.hit(Key::Enter);
        }
        let (Command::ChangePassword { old, .. }, _) = stage.command() else {
            panic!("another command");
        };
        assert_eq!(old.reveal(), "the one from now");
    }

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
    // A space is one only in a field.
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("Settings");
    stage.act("Change…", Action::Focus);
    stage.input(Input::Key {
        which: Key::Space as u32,
        key: Some(Key::Space),
        text: Some(" "),
        is_pressed: true,
        is_repeated: false,
    });
    assert!(stage.shows("Change…"));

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
    let changes: [fn(&mut Stage); 6] = [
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
        |stage| {
            stage.view.cover(true, stage.now);
            stage.view.cover(false, stage.now);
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
    assert!(stage.shows("Type the 24 words"));
    // Eight rows of three words.
    assert!(stage.place("The 24 words").height() > 8.0 * 30.0);
    stage.pass(ABOVE_TIME_TO_READ);
    double_click(&mut stage, "Back");
    assert!(stage.shows("Another file"));
}

#[test]
fn says_that_a_never_came_along() {
    for (never_save, text) in [
        (0, None),
        (1, Some("“never” for 1 website,")),
        (3, Some("“never” for 3 websites,")),
    ] {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate("Read a file…");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.input(Input::Dropped("/somewhere/a.rbmove".into()));
        stage.pass(ABOVE_TIME_TO_READ);
        stage.write(crate::recovery::TransferCode::generate().words().reveal());
        stage.hit(Key::Enter);
        let report = crate::transfer::Report {
            items: 2,
            never_save,
            two_versions: 0,
            unreadable_addresses: 0,
        };
        let file = Default::default();
        stage.reply(Reply::TransferStored { report, file });
        assert!(stage.shows("Everything has arrived"));
        assert_eq!(stage.shows("“never”"), text.is_some());
        assert!(text.is_none_or(|text| stage.shows(text)));
    }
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
    stage.pass(ABOVE_TIME_TO_READ);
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

/// How often the window is drawn within a second, if everything is looked at 50 times.
fn draws(stage: &mut Stage) -> usize {
    let mut count = 0;
    for _ in 0..50 {
        stage.now += Duration::from_millis(20);
        stage.view.wake(stage.now);
        count += usize::from(std::mem::take(&mut stage.view.is_changed));
    }
    count
}

#[test]
fn typing_and_deleting_move_only_for_a_moment() {
    for field in ["User name", "Password", "Note"] {
        // The pins of a password take longer than the caret.
        let few = if field == "Password" { 8..15 } else { 4..10 };
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.act(field, Action::Focus);
        stage.write("ab");
        assert!(few.contains(&draws(&mut stage)), "{field}");
        assert_eq!(draws(&mut stage), 0, "{field}");
        let before = stage.pixels();
        stage.write("c");
        assert!(few.contains(&draws(&mut stage)), "{field}");
        assert!(stage.pixels() != before, "{field}");
        stage.hit(Key::Backspace);
        assert!(stage.pixels() != before, "{field}");
        assert!(few.contains(&draws(&mut stage)), "{field}");
        assert!(stage.pixels() == before, "{field}");
        // Everything is in its place at once if the person wants that.
        stage.view.set_still(true, stage.now);
        assert_eq!(draws(&mut stage), 0, "{field}");
        stage.write("c");
        assert_eq!(draws(&mut stage), 0, "{field}");
        stage.hit(Key::Backspace);
        assert!(stage.pixels() == before, "{field}");
        assert_eq!(draws(&mut stage), 0, "{field}");
    }
}

#[test]
fn a_full_row_of_pins_still_shows_that_something_was_typed() {
    let mut stage = Stage::opened(overview(Some(Vec::new())));
    stage.activate("New login");
    stage.act("Password", Action::Focus);
    stage.write(&"x".repeat(100));
    stage.pass(400);
    let before = stage.pixels();
    for key in ["x", ""] {
        stage.write(key);
        if key.is_empty() {
            stage.hit(Key::Backspace);
        }
        assert!((8..15).contains(&draws(&mut stage)), "{key}");
        assert!(stage.pixels() == before, "{key}");
    }
}

#[test]
fn nothing_of_a_wrong_password_comes_back() {
    let field = |wrong: &str| {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.click("Change…");
        for text in [wrong, GOOD_PASSWORD, GOOD_PASSWORD] {
            stage.write(text);
            stage.pass(ABOVE_TIME_TO_READ);
            stage.hit(Key::Enter);
        }
        stage.pass(2_000);
        stage.reply(Reply::Failed(crate::Error::WrongKey));
        // The page still comes in.
        stage.pass(60);
        let rows = stage.place("Your master password now").y_range();
        let width = stage.size[0] as usize;
        stage.pixels()[rows.min as usize * width..rows.max as usize * width].to_vec()
    };
    assert!(field("made-up") == field("something much longer"));
}

#[test]
fn the_caret_is_where_egui_types() {
    let [r, g, b, _] = Look::when(false).accent_text.to_array();
    let color = u32::from_be_bytes([0, r, g, b]);
    let long = "wide words here ".repeat(30);
    for (name, text) in [
        ("User name", ""),
        ("User name", "hello "),
        ("User name", &long),
        ("Note", "a\nb\n\n"),
        ("Note", &long),
    ] {
        for key in [None, Some(Key::Home), Some(Key::ArrowLeft)] {
            let mut stage = Stage::opened(overview(Some(Vec::new())));
            stage.resize([980, 1200]);
            stage.activate("New login");
            stage.pass(ABOVE_TIME_TO_READ);
            stage.act(name, Action::Focus);
            stage.input(Input::Paste(text.into()));
            key.into_iter().for_each(|key| stage.hit(key));
            stage.pass(400);
            // Not the frame of the field, which has the same color.
            let inside = stage.place(name).shrink2(egui::vec2(8.0, 6.0));
            let places = (stage.pixels().into_iter().zip(0..)).filter(|(pixel, _)| *pixel == color);
            let places = places.map(|(_, at)| Pos2::new((at % 980) as f32, (at / 980) as f32));
            let caret =
                Rect::from_points(&places.filter(|at| inside.contains(*at)).collect::<Vec<_>>());
            let away = caret.center() - stage.view.text_at().unwrap().center();
            assert!(away.abs().max_elem() < 2.0, "{name} {key:?} {away:?}");
        }
    }
}

#[test]
fn a_letter_that_is_removed_from_a_shown_password_is_gone_at_once() {
    let picture = |text: &str, removed: usize| {
        let mut stage = Stage::opened(overview(Some(Vec::new())));
        stage.activate("New login");
        stage.activate("Show: Password");
        stage.act("Password", Action::Focus);
        stage.write(text);
        stage.pass(300);
        for _ in 0..removed {
            stage.hit(Key::Backspace);
        }
        // Without the caret, which still moves.
        stage.act("User name", Action::Focus);
        right_side(&mut stage)
    };
    assert!(picture("abW", 0) != picture("ab", 0));
    assert!(picture("abW", 1) == picture("ab", 0));
    assert!(picture("abWWW", 3) == picture("ab", 0));
}

#[test]
fn nothing_moves_while_nobody_can_see_it() {
    let mut stage = Stage::opened(overview(None));
    stage.click("Unlock");
    stage.pass(400);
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

/// Every letter is another one, so that the end shows where each of them went.
#[test]
fn letters_and_answers_go_where_they_belong_in_any_order() {
    for seed in 1..=25_u64 {
        let mut random = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed);
        let mut pick = |count: usize| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            (random >> 32) as usize % count
        };
        let mut stage = composing("Name");
        stage.input(Input::Composing(""));
        // Each letter, and what had the keyboard then.
        let mut typed: Vec<(String, String)> = Vec::new();
        let (mut word, mut paste, mut question) = (None, None, None);
        let mut can_answer_from = stage.now;
        let mut enter_since = None;
        // All of the password is chosen, so what comes next takes the place of what is before this.
        let mut chosen: Option<String> = None;
        let (mut replaced, mut may_be_gone) = (Vec::new(), String::new());
        let mut events = Vec::new();
        for _ in 0..60 {
            let event = pick(20);
            let place = ["Name", "User name", "Password", "Where to use it"][pick(4)];
            events.push((event, place));
            let letter = char::from_u32(0x4e00 + events.len() as u32).unwrap();
            let letter = letter.to_string();
            let field = stage.focused().label().unwrap_or_default().to_string();
            let is_field = ["Name", "User name", "Password"].contains(&field.as_str());
            let mut began = stage.now;
            if matches!(event, 0..=4 | 6) && field == "Password" {
                replaced.extend(chosen.take().map(|before| (before, letter.clone())));
            }
            match event {
                0..3 => {
                    stage.write(&letter);
                    typed.push((letter, field));
                }
                3 | 4 => {
                    stage.input(Input::Composing(&letter));
                    // It takes the place of what the word was until now.
                    typed.retain(|(old, _)| Some(old) != word.as_ref());
                    word = Some(letter.clone());
                    typed.push((letter, field));
                }
                5 => {
                    stage.input(Input::Composing(""));
                    if let Some(word) = word.take() {
                        if pick(3) > 0 {
                            stage.input(Input::Composed(&word));
                        } else {
                            typed.retain(|(old, _)| *old != word);
                        }
                    }
                }
                6 => {
                    if let Some(number) = ask_for_paste(&mut stage) {
                        paste = Some(Message::Pasted(number, Some(letter.as_str().into())));
                    }
                    typed.push((letter, field));
                }
                7 => {
                    if let Some(paste) = paste.take() {
                        stage.hear(paste);
                    }
                }
                8 | 9 if question.is_none() => {
                    chosen = None;
                    stage.click(place);
                }
                10 => {
                    stage.focus(false);
                    stage.pass(pick(700) as u64);
                    if pick(2) == 0 && question.is_none() {
                        chosen = None;
                        stage.click(place);
                    }
                    stage.focus(true);
                    can_answer_from = stage.now + TIME_TO_READ;
                    enter_since = None;
                    // It ends with the window.
                    word = None;
                }
                11 => STILL_IN_FRONT[0](&mut stage),
                12 if question.is_none() => {
                    question = Some(stage.ask(if pick(2) == 0 { unlock() } else { sign_in() }));
                    can_answer_from = stage.now + TIME_TO_READ;
                }
                12 => {
                    let mut yes = ["Continue", "Sign in"].into_iter();
                    let yes = yes.find(|yes| stage.find(yes).is_some());
                    stage.click(yes.expect("a question"));
                }
                // Or it would press what the Tab key has led to.
                13 if question.is_some() || is_field => {
                    began = *enter_since.get_or_insert(stage.now);
                    stage.input(down(Key::Enter, began < stage.now));
                }
                14 => {
                    // Not every system says so each time.
                    enter_since = None;
                    if pick(3) > 0 {
                        stage.key(Key::Enter, false);
                    }
                }
                // An input method takes these keys while it works on a word.
                15 if field == "Password" && word.is_none() => {
                    select_all(&mut stage);
                    chosen = Some(letter.clone());
                    may_be_gone = letter;
                }
                16 if word.is_none() => {
                    chosen = None;
                    stage.hit([Key::Delete, Key::ArrowLeft, Key::End][pick(3)]);
                }
                17 => {
                    chosen = None;
                    let modifiers = [Modifiers::default(), Modifiers::SHIFT][pick(2)];
                    hit_with(&mut stage, modifiers, Key::Tab);
                }
                18 => {
                    stage.view.moved(stage.now);
                    stage.look();
                }
                _ => stage.pass(pick(700) as u64),
            }
            if let Some(Ok(_)) = question.as_ref().map(Receiver::try_recv) {
                assert!(began >= can_answer_from, "{seed}: {events:?}");
                question = None;
            }
        }
        stage.focus(false);
        stage.focus(true);
        if question.is_some() {
            stage.view.close_button(stage.now);
        }
        stage.pass(ABOVE_TIME_TO_READ);
        let says_so = stage.shows(MISSING);
        // It may have none any more.
        stage.act("Name", Action::Focus);
        stage.hit(Key::End);
        stage.write("!");
        let login = saved(&mut stage);
        let password = login.password.reveal();
        for (before, letter) in &replaced {
            let is_behind = password.chars().any(|old| old.to_string() < *before);
            let is_mixed = is_behind && password.contains(letter);
            assert!(
                !is_mixed || says_so,
                "{seed}: {letter} in {password}, {events:?}"
            );
        }
        for (letter, field) in &typed {
            for (own, text) in [
                ("Name", login.name.as_str()),
                ("User name", &login.username),
                ("Password", login.password.reveal()),
            ] {
                let count = text.matches(letter.as_str()).count();
                let case = format!("{seed}: {letter} for {field} in {own}, {events:?}");
                assert!(count <= usize::from(own == field), "{case}");
                let is_lost = own == field && count == 0 && *letter > may_be_gone;
                assert!(!is_lost || own != "Password" || says_so, "{case}");
            }
        }
    }
}

#[test]
fn a_big_window_is_drawn_in_parts_that_fit() {
    let mut stage = Stage::opened(overview(Some(vec![login("shop.example", "someone").0])));
    let (width, height) = (1500, 2000);
    stage.resize([width, height]);
    stage.activate("shop.example, someone");
    stage.pass(1_000);
    let whole = stage.pixels();
    // So few rows are drawn in one part.
    for rows in [100, 600] {
        let mut top = vec![0; (width * rows) as usize];
        stage.view.draw(&mut top);
        assert!(whole.starts_with(&top));
    }
    // The line at the bottom belongs to the last part.
    let page = whole[0];
    let last = &whole[(width * (height - 100)) as usize..];
    assert!(last.iter().filter(|pixel| **pixel != page).count() > 500);
}

#[test]
fn what_does_not_fit_can_be_repaired_in_the_settings() {
    type Case = (&'static str, fn(&mut Overview), fn(&Command) -> bool);
    let cases: [Case; 2] = [
        (
            "Start without them",
            |overview| overview.sign_ins_do_not_fit = true,
            |command| matches!(command, Command::ForgetSignIns),
        ),
        (
            "Repair it",
            |overview| overview.device_does_not_fit = true,
            |command| matches!(command, Command::RepairDevice),
        ),
    ];
    for (action, change, is_right) in cases {
        let mut overview = overview(Some(Vec::new()));
        change(&mut overview);
        let mut stage = Stage::opened(overview);
        stage.activate("Settings");
        stage.pass(ABOVE_TIME_TO_READ);
        stage.activate(action);
        assert!(is_right(&stage.reply(Reply::Done)));
        assert!(stage.shows("Done."));
    }
}

/// It may have been repaired in between.
#[test]
fn damage_to_the_device_secret_is_said_each_time() {
    let mut stage = Stage::new(overview(None));
    for _ in 0..2 {
        stage.hear(Message::Backups(Ok(crate::setup::Notices {
            device_does_not_fit: true,
            ..Default::default()
        })));
        stage.pass(ABOVE_TIME_TO_READ);
        assert!(stage.shows("only your recovery code would open it."));
        stage.activate("Close this message");
        assert_eq!(stage.view.size(), None);
    }
}

#[test]
fn the_choice_in_the_browser_comes_before_the_system() {
    let mut stage = Stage::new(overview(None));
    let is_dark = |stage: &mut Stage, system: bool| {
        stage.view.set_dark(system, stage.now);
        stage.view.is_dark()
    };
    assert!(!is_dark(&mut stage, false) && is_dark(&mut stage, true));
    for chosen in [true, false] {
        // Also before the first window is there.
        stage.hear(Message::Theme(Some(chosen)));
        assert_eq!(is_dark(&mut stage, true), chosen);
        assert_eq!(is_dark(&mut stage, false), chosen);
    }
    stage.hear(Message::Theme(None));
    assert!(is_dark(&mut stage, true) && !is_dark(&mut stage, false));
}
