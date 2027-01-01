//! Uses the bar as a person does, without a window.

use constellation::connections::Connection;
use egui::epaint::Shape;
use egui::{Event, FullOutput, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, pos2, vec2};
use url::Url;

// Brings the list of domains that are shared by several people.
use servo as _;

use super::view::{HEIGHT, Mark, Order, Shown, Sound, Suggestion, Tab, View, WIDEST_TAB};
use super::{SOON, difference, rows};
use crate::tabs::Tabs;

const FIELD: Pos2 = pos2(500.0, 60.0);

struct Stage {
    view: View,
    shown: Shown,
    width: f32,
    has_window_focus: bool,
    time: f64,
    /// What the browser makes of the orders, for tests with groups.
    tabs: Option<Tabs<()>>,
}

/// A text on the screen, where it is, and the part of the bar that it's cut off at.
struct Text {
    text: String,
    rect: Rect,
    clip: Rect,
}

fn tab(number: u64, name: &str) -> Tab {
    Tab {
        number,
        name: name.into(),
        is_loading: false,
        icon: None,
        is_pinned: false,
        sound: Sound::None,
        capture: None,
        group: None,
    }
}

impl Stage {
    fn new(address: &str) -> Self {
        let mut stage = Self {
            view: View::new(false, false),
            shown: Shown {
                tabs: vec![tab(1, "First"), tab(2, "Second")],
                front: 1,
                address: Url::parse(address).ok(),
                ..Shown::default()
            },
            width: 1000.0,
            has_window_focus: true,
            time: 0.0,
            tabs: None,
        };
        stage.settle();
        stage
    }

    fn follow(&mut self) {
        let Some(tabs) = &self.tabs else { return };
        let names = ["One", "Two", "Three", "Four"];
        let all = tabs.iter().map(|it| Tab {
            group: it.group,
            ..tab(it.number, names[it.number as usize - 1])
        });
        self.shown.tabs = all.collect();
        self.shown.groups = tabs.groups().to_vec();
        self.shown.front = tabs.front().number;
    }

    fn pass(&mut self, events: Vec<Event>) -> (FullOutput, Vec<Order>) {
        self.time += 0.01;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 600.0))),
            time: Some(self.time),
            focused: self.has_window_focus,
            events,
            ..RawInput::default()
        };
        self.view.show(input, &self.shown)
    }

    fn input(&mut self, events: Vec<Event>) -> Vec<Order> {
        let (output, orders) = self.pass(events);
        output.drop_without_applying_deltas();
        for order in &orders {
            if let Some(tabs) = &mut self.tabs {
                match order {
                    Order::MoveTab(number, to) => tabs.move_to(*number, *to),
                    Order::JoinGroup(number, group) => tabs.join(*number, *group),
                    Order::MoveGroup(group, is_forward) => tabs.move_group(*group, *is_forward),
                    Order::FoldGroup(group, is_folded) => _ = tabs.fold(*group, *is_folded),
                    _ => {}
                }
                self.follow();
                continue;
            }
            match order {
                Order::ShowTab(number) => self.shown.front = *number,
                Order::MoveTab(number, to) => {
                    let tabs = &mut self.shown.tabs;
                    let from = tabs.iter().position(|tab| tab.number == *number);
                    let tab = tabs.remove(from.unwrap());
                    tabs.insert(*to, tab);
                }
                _ => {}
            }
        }
        orders
    }

    /// Goes on until nothing moves any more, which has to happen soon. Returns what can be read.
    fn settle(&mut self) -> Vec<Text> {
        for _ in 0..500 {
            let (mut output, orders) = self.pass(Vec::new());
            assert_eq!(orders, []);
            output.textures_delta.clear();
            if output
                .viewport_output
                .values()
                .all(|it| it.repaint_delay >= SOON)
            {
                let shapes = output.shapes.iter();
                return shapes
                    .filter_map(|shape| match &shape.shape {
                        Shape::Text(text) => Some(Text {
                            text: text.galley.text().into(),
                            rect: text.galley.rect.translate(text.pos.to_vec2()),
                            clip: shape.clip_rect,
                        }),
                        _ => None,
                    })
                    .collect();
            }
        }
        panic!("something never stops moving");
    }

    fn click(&mut self, at: Pos2, button: PointerButton) -> Vec<Order> {
        let press = |pressed| Event::PointerButton {
            pos: at,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let mut orders = self.input(vec![Event::PointerMoved(at), press(true)]);
        orders.extend(self.input(vec![press(false)]));
        orders
    }

    fn press(&mut self, key: Key) -> Vec<Order> {
        let press = |pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        self.input(vec![press(true), press(false)])
    }

    fn write(&mut self, text: &str) {
        let orders = self.input(vec![Event::Text(text.into())]);
        assert!(matches!(orders[..], [Order::Suggest(_)]), "{orders:?}");
    }
}

fn find<'a>(texts: &'a [Text], text: &str) -> &'a Text {
    let all: Vec<_> = texts.iter().map(|it| &it.text).collect();
    let found = texts.iter().find(|it| it.text == text);
    found.unwrap_or_else(|| panic!("no {text} in {all:?}"))
}

#[test]
fn the_site_can_always_be_read() {
    let long = "a.".repeat(100);
    for (address, site) in [
        ("https://example.com/", "example.com"),
        (
            &*format!("https://www.bank.test.{long}example.com/bank.test"),
            "example.com",
        ),
        (
            &*format!("http://{long}example.com:81/{long}"),
            "example.com:81",
        ),
        (
            &*format!("https://example.com/{}", "a".repeat(100_000)),
            "example.com",
        ),
        ("https://bank.test:pass@example.com/", "example.com"),
    ] {
        let mut stage = Stage::new(address);
        for width in [400.0, 1000.0, 3000.0] {
            stage.width = width;
            let texts = stage.settle();
            let site = find(&texts, site);
            assert!(site.clip.contains_rect(site.rect), "{address} at {width}");
            assert!(site.clip.width() > 100.0);
            let warns = texts.iter().any(|text| text.text == "Not secure");
            assert_eq!(warns, address.starts_with("http:"));
        }
    }
}

const LOCK: Pos2 = pos2(134.0, 60.0);
/// In a window that is 1000 points wide.
const SHIELD: Pos2 = pos2(902.0, 60.0);

fn encrypted(address: &str, connection: Connection) -> Stage {
    let mut stage = Stage::new(address);
    stage.shown.connection = Some(connection);
    stage.settle();
    stage
}

/// What the drawer says that opens under the lock.
fn answer(stage: &mut Stage) -> Option<String> {
    let texts = stage.settle();
    let [height, end] = stage.view.heights();
    assert_eq!(height, end);
    let below = texts.into_iter().find(|text| text.rect.top() > HEIGHT)?;
    assert!(below.rect.bottom() < end);
    Some(below.text)
}

#[test]
fn the_lock_says_how_the_page_was_encrypted() {
    for (connection, words) in [
        (Connection::Encrypted, "uses normal encryption"),
        (Connection::PostQuantum, "uses post-quantum encryption"),
    ] {
        for width in [400.0, 1000.0] {
            let mut stage = encrypted("https://example.com/", connection);
            stage.width = width;
            assert_eq!(answer(&mut stage), None);
            stage.click(LOCK, PointerButton::Primary);
            assert!(answer(&mut stage).is_some_and(|text| text.contains(words)));
            assert!(stage.view.has_keyboard());
            stage.click(LOCK, PointerButton::Primary);
            assert_eq!(answer(&mut stage), None);
            assert!(!stage.view.has_keyboard());
            stage.click(LOCK, PointerButton::Primary);
            assert!(answer(&mut stage).is_some());
            stage.press(Key::Escape);
            assert_eq!(answer(&mut stage), None);
            stage.click(LOCK, PointerButton::Primary);
            // As after a click on the page.
            stage.view.leave();
            assert_eq!(answer(&mut stage), None);
            stage.click(LOCK, PointerButton::Primary);
            stage.click(FIELD.min(pos2(300.0, 60.0)), PointerButton::Primary);
            assert_eq!(answer(&mut stage), None);
            find(&stage.settle(), "https://example.com/");
        }
    }
}

#[test]
fn the_lock_can_be_used_with_keys() {
    let mut stage = encrypted("https://example.com/", Connection::Encrypted);
    // Both tabs with their crosses, the button for a new one, the one to load it again, and the menu.
    for _ in 0..8 {
        stage.press(Key::Tab);
        assert_eq!(answer(&mut stage), None);
    }
    stage.press(Key::Enter);
    assert!(answer(&mut stage).is_some());
}

#[test]
fn an_answer_about_another_page_is_gone_at_once() {
    let changes: [fn(&mut Shown); 4] = [
        |shown| shown.address = Url::parse("https://example.org/").ok(),
        |shown| shown.address = None,
        |shown| shown.connection = Some(Connection::PostQuantum),
        |shown| shown.connection = None,
    ];
    for change in changes {
        let mut stage = encrypted("https://example.com/", Connection::Encrypted);
        stage.click(LOCK, PointerButton::Primary);
        assert!(answer(&mut stage).is_some());
        change(&mut stage.shown);
        stage.input(Vec::new());
        assert_eq!(stage.view.heights(), [HEIGHT; 2]);
        assert!(!stage.view.has_keyboard());
    }
    // A page can change the rest of its address all the time.
    let mut stage = encrypted("https://example.com/", Connection::Encrypted);
    stage.click(LOCK, PointerButton::Primary);
    stage.shown.address = Url::parse("https://example.com/#2").ok();
    assert!(answer(&mut stage).is_some());
}

#[test]
fn only_an_encrypted_page_has_a_lock_to_click() {
    let without = Stage::new("https://example.com/");
    // Not even if something went wrong elsewhere.
    let plain = encrypted("http://example.com/", Connection::PostQuantum);
    for mut stage in [without, plain] {
        stage.click(LOCK, PointerButton::Primary);
        assert_eq!(answer(&mut stage), None);
    }
}

#[test]
fn the_shield_says_what_was_blocked_and_turns_it_off() {
    let mut stage = Stage::new("https://example.com/");
    for (blocked, words, button) in [
        (Some(0), "none in this tab yet", "Turn off for this site"),
        (Some(1), "1 ad or", "Turn off for this site"),
        (Some(12), "12 ads and", "Turn off for this site"),
        (None, "not blocked on example.com", "Turn on for this site"),
    ] {
        stage.shown.blocked = blocked;
        stage.click(SHIELD, PointerButton::Primary);
        assert!(answer(&mut stage).is_some_and(|text| text.contains(words)));
        assert!(stage.view.has_keyboard());
        let button = find(&stage.settle(), button).rect.center();
        let orders = stage.click(button, PointerButton::Primary);
        assert_eq!(orders, [Order::SwitchBlocking]);
        assert_eq!(answer(&mut stage), None);
        assert!(!stage.view.has_keyboard());
    }
}

#[test]
fn a_private_window_says_what_it_does() {
    let mut stage = Stage::new("");
    assert_eq!(answer(&mut stage), None);
    stage.shown.is_private = true;
    // While there is no page, nobody has to ask.
    assert!(answer(&mut stage).is_some_and(|text| text.contains("window is private")));
    stage.shown.address = Url::parse("https://example.com/").ok();
    assert_eq!(answer(&mut stage), None);
    let sign = find(&stage.settle(), "Private").rect.center();
    stage.click(sign, PointerButton::Primary);
    assert!(answer(&mut stage).is_some_and(|text| text.contains("window is private")));
    // The tabs leave room for it.
    stage.shown.tabs = (1..40).map(|number| tab(number, "Name")).collect();
    let texts = stage.settle();
    let sign = find(&texts, "Private").rect;
    let tabs = texts.iter().filter(|text| text.text == "Name");
    assert!(tabs.into_iter().all(|tab| tab.clip.right() < sign.left()));
}

#[test]
fn the_shield_can_be_used_with_keys() {
    let mut stage = Stage::new("https://example.com/");
    stage.click(SHIELD, PointerButton::Primary);
    stage.settle();
    stage.press(Key::Tab);
    assert!(answer(&mut stage).is_some());
    assert_eq!(stage.press(Key::Enter), [Order::SwitchBlocking]);
}

#[test]
fn only_a_page_from_the_web_has_a_shield() {
    for (address, width) in [
        ("", 1000.0),
        ("file:///a.html", 1000.0),
        // The site needs the room.
        ("https://example.com/", 400.0),
    ] {
        let mut stage = Stage::new(address);
        stage.width = width;
        stage.settle();
        stage.click(SHIELD - vec2(1000.0 - width, 0.0), PointerButton::Primary);
        assert_eq!(answer(&mut stage), None, "{address}");
    }
}

#[test]
fn a_very_long_site_is_cut_off_at_its_start() {
    let name = "a".repeat(60);
    let address = format!("https://{name}.co.uk/path");
    let mut stage = Stage::new(&address);
    stage.width = 400.0;
    let texts = stage.settle();
    let site = find(&texts, &address[8..address.len() - 5]);
    assert!(site.rect.left() < site.clip.left());
    assert!((site.rect.right() - site.clip.right()).abs() < 1.0);
    let mark = find(&texts, "…");
    assert!(mark.clip.contains_rect(mark.rect) && mark.rect.right() <= site.clip.left());
    stage.width = 1000.0;
    assert!(stage.settle().iter().all(|text| text.text != "…"));
}

#[test]
fn an_address_is_typed_and_opened() {
    let mut stage = Stage::new("https://example.com/path");
    assert!(!stage.view.has_keyboard());
    assert_eq!(stage.click(FIELD, PointerButton::Primary), []);
    assert!(stage.view.has_keyboard());
    // All of it, also what is left out otherwise.
    find(&stage.settle(), "https://example.com/path");
    stage.write("rust");
    stage.write("-lang.org");
    let orders = stage.press(Key::Enter);
    assert_eq!(orders, [Order::Open("rust-lang.org".into())]);
    assert!(!stage.view.has_keyboard());
    // Until the new page is there, it's still the old one.
    find(&stage.settle(), "example.com");
}

#[test]
fn a_long_address_is_edited_from_its_start() {
    let address = format!("http://evil.test/{}/https://bank.test/", "a".repeat(500));
    let mut stage = Stage::new(&address);
    stage.click(FIELD, PointerButton::Primary);
    let texts = stage.settle();
    let typed = find(&texts, &address);
    assert!(typed.clip.x_range().contains(typed.rect.left()));
    // All of it is selected.
    stage.write("a.b");
    assert_eq!(stage.press(Key::Enter), [Order::Open("a.b".into())]);
}

#[test]
fn a_name_and_a_password_are_not_edited() {
    let mut stage = Stage::new("https://www.bank.test:443%2Flogin@evil.test/a");
    assert_eq!(stage.click(FIELD, PointerButton::Primary), []);
    find(&stage.settle(), "https://evil.test/a");
}

#[test]
fn keys_go_to_the_field_right_after_the_click() {
    let mut stage = Stage::new("https://example.com/");
    let press = Event::PointerButton {
        pos: FIELD,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    };
    stage.input(vec![Event::PointerMoved(FIELD), press]);
    assert!(stage.view.has_keyboard());
    stage.write("a.b");
    assert_eq!(stage.press(Key::Enter), [Order::Open("a.b".into())]);
}

#[test]
fn an_empty_tab_waits_for_an_address() {
    // From the start, also before the window has its size and the keyboard.
    let mut stage = Stage::new("");
    stage.has_window_focus = false;
    stage.view = View::new(false, false);
    stage.view.edit("");
    for width in [0.0, 1000.0] {
        stage.width = width;
        stage.input(Vec::new());
    }
    stage.settle();
    assert!(stage.view.has_keyboard());
    stage.has_window_focus = true;

    let second = find(&stage.settle(), "Second").rect.center();
    let press = |pressed| Event::PointerButton {
        pos: second,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    let orders = stage.input(vec![Event::PointerMoved(second), press(true)]);
    assert_eq!(orders, [Order::ShowTab(2)]);
    stage.view.edit("");
    stage.input(vec![press(false)]);
    stage.write("a.b");
    assert_eq!(stage.press(Key::Enter), [Order::Open("a.b".into())]);
}

#[test]
fn what_was_typed_goes_when_the_person_leaves() {
    let mut stage = Stage::new("https://example.com/");
    let leaves: [fn(&mut Stage); 2] = [
        |stage| {
            assert_eq!(stage.press(Key::Escape), []);
            // What comes next isn't for the page yet.
            assert!(stage.view.has_keyboard());
            find(&stage.settle(), "https://example.com/");
            stage.write("bank.example");
            find(&stage.settle(), "bank.example");
            stage.press(Key::Escape);
            stage.press(Key::Escape);
        },
        |stage| stage.view.leave(),
    ];
    for leave in leaves {
        stage.view.edit("https://example.com/");
        assert_eq!(stage.input(Vec::new()), []);
        stage.write("bank.test");
        find(&stage.settle(), "bank.test");
        leave(&mut stage);
        stage.input(Vec::new());
        assert!(!stage.view.has_keyboard());
        let texts = stage.settle();
        find(&texts, "example.com");
        assert!(texts.iter().all(|text| !text.text.contains("bank")));
    }
}

#[test]
fn an_address_that_is_too_long_is_not_offered_in_part() {
    let mut stage = Stage::new("https://example.com/");
    stage.view.edit(&"a".repeat(5000));
    assert!(stage.settle().iter().all(|text| !text.text.contains("aa")));
    // Nothing to open.
    assert_eq!(stage.press(Key::Enter), []);
}

#[test]
fn tabs_are_shown_opened_and_closed() {
    let mut stage = Stage::new("https://example.com/");
    let texts = stage.settle();
    let second = find(&texts, "Second").rect.center();
    assert_eq!(
        stage.click(second, PointerButton::Primary),
        [Order::ShowTab(2)]
    );
    assert_eq!(
        stage.click(second, PointerButton::Middle),
        [Order::CloseTab(2)]
    );
    let cross = pos2(8.0 + 2.0 * 220.0 - 17.0, 22.0);
    assert_eq!(
        stage.click(cross, PointerButton::Primary),
        [Order::CloseTab(2)]
    );
    let plus = pos2(8.0 + 2.0 * 220.0 + 20.0, 21.0);
    assert_eq!(stage.click(plus, PointerButton::Primary), [Order::NewTab]);
    // The one in front is there already.
    assert_eq!(stage.click(second, PointerButton::Primary), []);
}

#[test]
fn buttons_only_work_when_there_is_something_to_do() {
    let mut stage = Stage::new("https://example.com/");
    let all = |stage: &mut Stage| {
        let click = |x| stage.click(pos2(x, 60.0), PointerButton::Primary);
        [24.0, 58.0, 92.0, 942.0].map(click).concat()
    };
    assert_eq!(all(&mut stage), [Order::Reload]);
    (stage.shown.can_go_back, stage.shown.can_go_forward) = (true, true);
    stage.shown.has_vault = true;
    stage.settle();
    assert_eq!(
        all(&mut stage),
        [Order::Back, Order::Forward, Order::Reload, Order::ShowVault]
    );
    stage.shown.tabs[0].is_loading = true;
    stage.pass(vec![]);
    let again = stage.click(pos2(92.0, 60.0), PointerButton::Primary);
    assert_eq!(again, [Order::Stop]);
    stage.shown = Shown {
        tabs: vec![tab(1, "New tab")],
        front: 1,
        ..Shown::default()
    };
    stage.settle();
    assert_eq!(all(&mut stage), []);
}

#[test]
fn an_update_can_be_started_and_leaves_room_for_the_address() {
    let mut stage = Stage::new("https://example.com/");
    let place = pos2(890.0, 60.0);
    assert_eq!(stage.click(place, PointerButton::Primary), []);
    stage.view.leave();
    stage.shown.has_update = true;
    let names = ["Update (closes all tabs)", "Restart to update"];
    for (keeps_tabs, name) in [false, true].into_iter().zip(names) {
        stage.shown.keeps_tabs = keeps_tabs;
        let texts = stage.settle();
        let button = find(&texts, name).rect;
        assert!(button.contains(place));
        assert!(find(&texts, "example.com").clip.right() < button.left());
        assert_eq!(stage.click(place, PointerButton::Primary), [Order::Update]);
    }
    stage.width = 400.0;
    let texts = stage.settle();
    assert!(texts.iter().all(|it| !names.contains(&&*it.text)));
    assert!(find(&texts, "example.com").clip.width() > 150.0);
    let place = pos2(340.0, 60.0);
    assert_eq!(stage.click(place, PointerButton::Primary), [Order::Update]);
}

#[test]
fn the_tab_in_front_can_be_seen_among_many() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs = (1..=60)
        .map(|number| tab(number, &format!("T{number}")))
        .collect();
    for front in [1, 30, 60] {
        stage.shown.front = front;
        let texts = stage.settle();
        let name = find(&texts, &format!("T{front}"));
        assert!(name.clip.contains_rect(name.rect), "{front}");
    }
}

#[test]
fn nothing_moves_while_a_page_takes_long() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs[0].is_loading = true;
    stage.settle();
    stage.shown.tabs[0].is_loading = false;
    stage.settle();
}

#[test]
fn only_the_line_is_drawn_again_while_a_page_loads() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs[0].is_loading = true;
    // The pin of the tab moves first.
    for _ in 0..100 {
        stage.input(Vec::new());
    }
    let mut picture = || {
        let (mut output, _) = stage.pass(Vec::new());
        output.textures_delta.clear();
        (stage.view.context).tessellate(output.shapes, output.pixels_per_point)
    };
    let changed = difference(&picture(), &picture());
    assert_eq!(rows(changed, 1.0, 84), 82..84);
    assert_eq!(rows(changed, 1.5, 126), 123..126);
    assert!(rows(difference(&[], &[]), 1.0, 84).is_empty());
}

/// Clicks on everything beside the address, from the left. The address itself does nothing then, and
/// the button for the menu is always there.
fn beside_the_address(stage: &mut Stage) -> Vec<Order> {
    let mut orders = Vec::new();
    for step in 0..60_u8 {
        let x = stage.width - 200.0 + 3.0 * f32::from(step);
        orders.extend(stage.click(pos2(x, 60.0), PointerButton::Primary));
        stage.view.leave();
    }
    orders.dedup();
    orders.retain(|order| *order != Order::ShowMenu);
    orders
}

#[test]
fn logins_have_buttons_while_there_is_something_to_do() {
    use Order::{FindLogins, MakeUpPassword, SaveLogin};
    let mut stage = Stage::new("https://example.com/");
    for width in [400.0, 1000.0] {
        stage.width = width;
        for (can_fill, can_make_up, can_save, expected) in [
            (false, false, false, &[][..]),
            (true, false, false, &[FindLogins]),
            (false, false, true, &[SaveLogin]),
            (true, false, true, &[FindLogins, SaveLogin]),
            (false, true, false, &[MakeUpPassword]),
            (false, true, true, &[MakeUpPassword, SaveLogin]),
            // The list has that then.
            (true, true, false, &[FindLogins]),
        ] {
            stage.shown.can_fill = can_fill;
            stage.shown.can_make_up = can_make_up;
            stage.shown.can_save = can_save;
            let texts = stage.settle();
            assert_eq!(beside_the_address(&mut stage), expected);
            let has = |name| texts.iter().any(|text| text.text == name);
            let has_words = width > 500.0;
            assert_eq!(has("Fill in login"), can_fill && has_words);
            assert_eq!(has("New password"), can_make_up && !can_fill && has_words);
            assert_eq!(has("Save login"), can_save && has_words);
            if can_fill {
                let center = stage.view.login_button.center();
                assert_eq!(stage.click(center, PointerButton::Primary), [FindLogins]);
            }
        }
    }
}

#[test]
fn the_site_can_be_read_beside_the_buttons_for_logins() {
    for address in [
        "https://example.com/",
        "http://example.com/",
        "https://www.shop.example.com/a/long/path",
    ] {
        let mut stage = encrypted(address, Connection::Encrypted);
        (stage.shown.can_fill, stage.shown.can_save) = (true, true);
        for has_update in [false, true] {
            stage.shown.has_update = has_update;
            for width in (400..1000_u16).step_by(10) {
                stage.width = f32::from(width);
                let texts = stage.settle();
                let site = find(&texts, "example.com");
                assert!(site.clip.contains_rect(site.rect), "{address} at {width}");
            }
        }
    }
}

#[test]
fn the_button_for_downloads_comes_with_the_first_one() {
    let mut stage = Stage::new("https://example.com/");
    // Beside the key at the right end.
    let place = pos2(908.0, 60.0);
    assert!(
        !stage
            .click(place, PointerButton::Primary)
            .contains(&Order::ShowFiles)
    );
    stage.shown.has_files = true;
    stage.settle();
    stage.shown.arriving = Some(0.5);
    stage.settle();
    assert_eq!(
        stage.click(place, PointerButton::Primary),
        [Order::ShowFiles]
    );
}

#[test]
fn words_in_the_page_can_be_looked_for() {
    let mut stage = Stage::new("https://example.com/");
    let find = |words: &str, step| Order::Find(words.into(), step);
    let closed = stage.view.height();
    stage.view.search();
    assert!(stage.view.has_keyboard());
    assert!(stage.view.height() > closed);
    stage.settle();
    let write = |text: &str| vec![Event::Text(text.into())];
    assert_eq!(stage.input(write("two")), [find("two", 0)]);
    stage.shown.found = Some([1, 2]);
    super::tests::find(&stage.settle(), "1 of 2");
    // The field keeps the keyboard, so that Enter goes from one to the next.
    assert_eq!(stage.press(Key::Enter), [find("two", 1)]);
    assert_eq!(stage.press(Key::Enter), [find("two", 1)]);
    stage.view.step(-1);
    assert_eq!(stage.input(Vec::new()), [find("two", -1)]);
    stage.shown.found = Some([0, 0]);
    super::tests::find(&stage.settle(), "Not found");

    // The page gets its room and the keyboard back.
    assert_eq!(stage.press(Key::Escape), [find("", 0)]);
    assert!(!stage.view.has_keyboard());
    assert_eq!(stage.view.height(), closed);

    // The last words are there again, but the page doesn't hear of them yet. What the person types
    // replaces them.
    stage.view.search();
    assert_eq!(stage.input(Vec::new()), []);
    assert_eq!(stage.input(write("x")), [find("x", 0)]);
    assert_eq!(stage.press(Key::Escape), [find("", 0)]);
    stage.view.step(1);
    assert_eq!(stage.input(Vec::new()), [find("x", 1)]);
    // Another site doesn't hear of them at all.
    stage.shown.address = Some(Url::parse("https://evil.test/").unwrap());
    stage.view.step(1);
    assert_eq!(stage.input(Vec::new()), [find("", 0)]);
    assert_eq!(stage.press(Key::Enter), [find("", 1)]);
    assert_eq!(stage.input(write("x")), [find("x", 0)]);
    assert_eq!(stage.press(Key::Escape), [find("", 0)]);
    stage.shown.address = Some(Url::parse("http://evil.test/").unwrap());
    stage.view.search();
    stage.view.step(1);
    assert_eq!(stage.input(Vec::new()), [find("", 0)]);
    assert_eq!(stage.input(write("x")), [find("x", 0)]);
    // They were for this tab only.
    stage.shown.front = 2;
    assert_eq!(stage.input(Vec::new()), [find("", 0)]);
    assert_eq!(stage.view.height(), closed);
}

fn suggestion(address: &str, title: &str) -> Suggestion {
    Suggestion {
        address: Url::parse(address).unwrap(),
        title: title.into(),
        is_marked: false,
    }
}

#[test]
fn pages_from_before_can_be_chosen_below_the_address() {
    let mut stage = Stage::new("https://example.com/");
    let start = |stage: &mut Stage| {
        stage.view.edit("");
        stage.settle();
        stage.write("ne");
    };
    start(&mut stage);
    let pages = [("https://news.test/", "News"), ("https://net.test/", "")];
    let pages = pages.map(|(address, title)| suggestion(address, title));
    // These were for something else.
    stage.shown.suggested = ("n".into(), pages.to_vec());
    assert!(stage.settle().iter().all(|it| it.text != "News"));
    stage.shown.suggested.0 = "ne".into();
    let texts = stage.settle();
    let news = find(&texts, "News").rect;
    assert!(news.top() > HEIGHT && find(&texts, "news.test").rect.left() > news.right());
    assert!(find(&texts, "net.test").rect.top() > news.bottom());

    let open = |text: &str| [Order::Open(text.into())];
    assert_eq!(stage.press(Key::Enter), open("ne"));
    start(&mut stage);
    stage.settle();
    assert_eq!(stage.press(Key::ArrowDown), []);
    assert_eq!(stage.press(Key::ArrowDown), []);
    assert_eq!(stage.press(Key::Enter), open("https://net.test/"));
    start(&mut stage);
    stage.settle();
    for key in [Key::ArrowUp, Key::ArrowUp, Key::ArrowUp] {
        assert_eq!(stage.press(key), []);
    }
    assert_eq!(stage.press(Key::Enter), open("ne"));
    start(&mut stage);
    stage.settle();
    // The mouse can be there by accident.
    stage.input(vec![Event::PointerMoved(news.center() - vec2(5.0, 0.0))]);
    stage.input(vec![Event::PointerMoved(news.center())]);
    assert_eq!(stage.press(Key::Enter), open("ne"));
    start(&mut stage);
    stage.settle();
    let clicked = stage.click(news.center(), PointerButton::Primary);
    assert_eq!(clicked, open("https://news.test/"));
    // It's gone, and what is below belongs to the page again.
    assert!(stage.settle().iter().all(|it| it.text != "News"));
    assert_eq!(stage.view.heights(), [HEIGHT; 2]);
}

#[test]
fn a_page_can_be_marked_with_the_star() {
    let mut stage = Stage::new("https://example.com/");
    let place = pos2(876.0, 60.0);
    assert_eq!(stage.click(place, PointerButton::Primary), []);
    stage.view.leave();
    stage.shown.is_marked = Some(false);
    stage.settle();
    assert_eq!(stage.click(place, PointerButton::Primary), [Order::Mark]);
    let menu = pos2(976.0, 60.0);
    assert_eq!(stage.click(menu, PointerButton::Primary), [Order::ShowMenu]);
}

fn numbers(stage: &Stage) -> Vec<u64> {
    stage.shown.tabs.iter().map(|tab| tab.number).collect()
}

/// Takes the tab at `from` to `to`, in small steps. The button stays down.
fn drag(stage: &mut Stage, from: f32, to: f32) {
    let at = |x| pos2(x, 22.0);
    let press = Event::PointerButton {
        pos: at(from),
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    };
    stage.input(vec![Event::PointerMoved(at(from)), press]);
    for step in 1..=20 {
        let x = from + (to - from) * step as f32 / 20.0;
        stage.input(vec![Event::PointerMoved(at(x))]);
    }
}

fn let_go(stage: &mut Stage, x: f32) {
    stage.input(vec![Event::PointerButton {
        pos: pos2(x, 22.0),
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    }]);
}

#[test]
fn a_tab_can_be_moved_with_the_mouse() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs = vec![
        tab(1, "One"),
        tab(2, "Two"),
        tab(3, "Three"),
        tab(4, "Four"),
    ];
    let left = |stage: &mut Stage, name: &str| find(&stage.settle(), name).rect.left();
    let places = ["One", "Two", "Three", "Four"].map(|name| left(&mut stage, name));
    let width = places[1] - places[0];

    // It's in front as soon as it's held, and stays at the mouse.
    drag(&mut stage, places[1], places[1] + width * 1.2);
    assert_eq!((numbers(&stage), stage.shown.front), (vec![1, 3, 2, 4], 2));
    let held = left(&mut stage, "Two");
    assert!((held - places[1] - width * 1.2).abs() < 1.0, "{held}");
    // The others make room.
    assert!((left(&mut stage, "Three") - places[1]).abs() < 1.0);
    let_go(&mut stage, places[1] + width * 1.2);
    assert!((left(&mut stage, "Two") - places[2]).abs() < 1.0);

    // Not further than the last place, and back to the first.
    drag(&mut stage, places[0], 5000.0);
    let_go(&mut stage, 5000.0);
    assert_eq!(numbers(&stage), [3, 2, 4, 1]);
    drag(&mut stage, places[3], -5000.0);
    let_go(&mut stage, -5000.0);
    assert_eq!(numbers(&stage), [1, 3, 2, 4]);

    // A click that shakes a little moves nothing.
    drag(&mut stage, places[0], places[0] + 3.0);
    let_go(&mut stage, places[0] + 3.0);
    assert_eq!(numbers(&stage), [1, 3, 2, 4]);
}

#[test]
fn pinned_tabs_are_small_and_always_there() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs = (1..=40)
        .map(|number| tab(number, &number.to_string()))
        .collect();
    for tab in &mut stage.shown.tabs[..2] {
        tab.is_pinned = true;
    }
    stage.shown.front = 40;
    let texts = stage.settle();
    let is_there = |name: &str| {
        texts
            .iter()
            .any(|text| text.text == name && text.clip.is_positive())
    };
    assert!(!is_there("1") && is_there("40"));
    // Both can be pressed, although most of the others are hidden on this side.
    let place = |number: u64| pos2(8.0 + (number as f32 - 0.5) * 40.0, 22.0);
    for number in [1, 2] {
        stage.click(place(number), PointerButton::Primary);
        assert_eq!(stage.shown.front, number);
        stage.settle();
    }
    // They have no cross, so nobody closes them by accident.
    let menu = stage.click(place(2), PointerButton::Secondary);
    assert_eq!(menu, [Order::ShowTabMenu(2, 48)]);
    // One that isn't pinned stays behind them.
    stage.settle();
    drag(&mut stage, 200.0, 10.0);
    let_go(&mut stage, 10.0);
    assert_eq!(numbers(&stage)[..2], [1, 2]);
}

#[test]
fn a_tab_can_be_dragged_to_where_the_others_are_hidden() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs = (1..=40)
        .map(|number| tab(number, &number.to_string()))
        .collect();
    stage.settle();
    drag(&mut stage, 60.0, 940.0);
    for _ in 0..600 {
        stage.input(Vec::new());
    }
    let_go(&mut stage, 940.0);
    assert_eq!(numbers(&stage)[39], 1);
    stage.settle();
}

/// Of the group in these tests.
const GROUP: u64 = 5;

/// Four tabs, and those in `own` are the group.
fn with_group(name: &str, own: std::ops::RangeInclusive<u64>) -> Stage {
    let mut stage = Stage::new("https://example.com/");
    let mut tabs = Tabs::new();
    (0..3).for_each(|_| tabs.open());
    assert_eq!(tabs.begin_group(*own.start(), 8), Some(GROUP));
    own.for_each(|tab| tabs.join(tab, Some(GROUP)));
    tabs.group_mut(GROUP).unwrap().name = name.into();
    stage.tabs = Some(tabs);
    stage.follow();
    stage.settle();
    stage
}

fn members(stage: &Stage) -> Vec<(u64, bool)> {
    let tabs = stage.shown.tabs.iter();
    tabs.map(|tab| (tab.number, tab.group.is_some())).collect()
}

#[test]
fn a_group_hides_its_tabs_behind_its_name() {
    let mut stage = with_group("Trip", 2..=3);
    let texts = stage.settle();
    let sign = find(&texts, "Trip").rect;
    let [one, two, four] = ["One", "Two", "Four"].map(|name| find(&texts, name).rect.left());
    assert!(one < sign.left() && sign.right() < two && two < four);
    let menu = stage.click(sign.center(), PointerButton::Secondary);
    assert!(matches!(menu[..], [Order::ShowGroupMenu(GROUP, _)]));
    let fold = stage.click(sign.center(), PointerButton::Primary);
    assert_eq!(fold, [Order::FoldGroup(GROUP, true)]);
    let texts = stage.settle();
    assert!(!texts.iter().any(|it| ["Two", "Three"].contains(&&*it.text)));
    assert!(find(&texts, "Four").rect.left() < four);
    let open = stage.click(sign.center(), PointerButton::Primary);
    assert_eq!(open, [Order::FoldGroup(GROUP, false)]);
    assert_eq!(find(&stage.settle(), "Four").rect.left(), four);

    // A long name leaves room for the tabs.
    stage.shown.groups[0].name = "long ".repeat(8);
    assert!(find(&stage.settle(), "Two").rect.left() < 420.0);
}

#[test]
fn tabs_get_into_a_group_and_out_with_the_mouse() {
    for (name, own, from, over, expected) in [
        // To each of its tabs, from both sides.
        (
            "",
            2..=3,
            "One",
            "Two",
            [(2, true), (1, true), (3, true), (4, false)],
        ),
        (
            "",
            2..=3,
            "Four",
            "Three",
            [(1, false), (2, true), (4, true), (3, true)],
        ),
        (
            "Trip",
            2..=2,
            "Three",
            "Two",
            [(1, false), (3, true), (2, true), (4, false)],
        ),
        // Out at both ends of the bar.
        (
            "Trip",
            1..=2,
            "Two",
            "",
            [(2, false), (1, true), (3, false), (4, false)],
        ),
        (
            "Trip",
            3..=4,
            "Three",
            "end",
            [(1, false), (2, false), (4, true), (3, false)],
        ),
        // Between others.
        (
            "",
            1..=2,
            "Two",
            "Four",
            [(1, true), (3, false), (4, false), (2, false)],
        ),
    ] {
        let mut stage = with_group(name, own);
        let texts = stage.settle();
        let place = |name: &str| match name {
            "" => -500.0,
            "end" => 5000.0,
            name => find(&texts, name).rect.left() + 20.0,
        };
        let (start, end) = (place(from), place(over));
        drag(&mut stage, start, end);
        for _ in 0..5 {
            stage.input(Vec::new());
        }
        let after = members(&stage);
        // It has found its place.
        for _ in 0..5 {
            assert!(
                stage.input(Vec::new()).is_empty(),
                "{from} to {over}: {after:?}"
            );
        }
        let_go(&mut stage, end);
        assert_eq!(members(&stage), expected, "{from} to {over}");
        stage.settle();
    }
}

#[test]
fn a_group_moves_with_all_its_tabs() {
    let mut stage = with_group("Trip", 2..=3);
    let sign = find(&stage.settle(), "Trip").rect.center().x;
    drag(&mut stage, sign, 5000.0);
    let_go(&mut stage, 5000.0);
    assert_eq!(numbers(&stage), [1, 4, 2, 3]);
    let sign = find(&stage.settle(), "Trip").rect.center().x;
    drag(&mut stage, sign, -5000.0);
    let_go(&mut stage, -5000.0);
    assert_eq!(numbers(&stage), [2, 3, 1, 4]);
    // Its only tab takes it along.
    let mut stage = with_group("Trip", 2..=2);
    let two = find(&stage.settle(), "Two").rect.left();
    drag(&mut stage, two, 5000.0);
    let_go(&mut stage, 5000.0);
    let all = [(1, false), (3, false), (4, false), (2, true)];
    assert_eq!(members(&stage), all);
    // Others get past a folded one.
    let mut stage = with_group("Trip", 2..=3);
    stage.tabs.as_mut().unwrap().fold(GROUP, true);
    stage.follow();
    let one = find(&stage.settle(), "One").rect.left();
    drag(&mut stage, one, one + 150.0);
    let_go(&mut stage, one + 150.0);
    assert_eq!(numbers(&stage), [2, 3, 1, 4]);
    let one = find(&stage.settle(), "One").rect.left();
    drag(&mut stage, one, one - 150.0);
    let_go(&mut stage, one - 150.0);
    assert_eq!(numbers(&stage), [1, 2, 3, 4]);
}

#[test]
fn bookmarks_stand_below_the_address() {
    let mark = |name: &str, address: Option<&str>| Mark {
        name: name.into(),
        address: address.map(Into::into),
    };
    let mut stage = Stage::new("https://a.test");
    stage.shown.marks = Some([].into());
    let texts = stage.settle();
    assert!(
        find(
            &texts,
            "The pages that you mark with the star show up here."
        )
        .rect
        .top()
            > HEIGHT
    );
    let height = stage.view.height();
    assert!(height > HEIGHT);
    assert_eq!(stage.view.heights(), [height; 2]);

    let marks = [
        mark("Work", None),
        mark("News", Some("https://news.test/")),
        mark(
            "A very long name that doesn't fit on the bar",
            Some("https://long.test/"),
        ),
        mark("Last", Some("https://last.test/")),
    ];
    stage.shown.marks = Some(marks.into());
    let texts = stage.settle();
    let at = |name| find(&texts, name).rect.center();
    let left = |orders: Vec<Order>| match &orders[..] {
        [Order::ShowFolder(name, left)] if name == "Work" => *left,
        [Order::ShowFolderMenu(name, left)] if name == "Work" => *left,
        [Order::ShowMarkMenu(address, left)] if address == "https://news.test/" => *left,
        _ => panic!("{orders:?}"),
    };
    let first = left(stage.click(at("Work"), PointerButton::Primary));
    assert_eq!(first, 8);
    let menu = left(stage.click(at("Work"), PointerButton::Secondary));
    assert_eq!(menu, first);
    assert!(left(stage.click(at("News"), PointerButton::Secondary)) > first);
    let news = || "https://news.test/".to_owned();
    let open = [Order::Open(news())];
    assert_eq!(stage.click(at("News"), PointerButton::Primary), open);
    let behind = [Order::OpenBehind(news())];
    assert_eq!(stage.click(at("News"), PointerButton::Middle), behind);
    // The page has the keyboard after that.
    assert!(!stage.view.has_keyboard());
    let long = find(&texts, "A very long name that doesn't fit on the bar");
    assert!(long.clip.right() < long.rect.right() && long.clip.right() < at("Last").x);

    // The last ones are in a menu if there is no room.
    stage.width = 330.0;
    let texts = stage.settle();
    assert!(!texts.iter().any(|text| text.text == "Last"));
    let end = find(&texts, "News").rect.right() + 24.0;
    let orders = stage.click(pos2(end, at("News").y), PointerButton::Primary);
    assert!(
        matches!(orders[..], [Order::ShowOtherMarks(2, _)]),
        "{orders:?}"
    );

    stage.shown.marks = None;
    stage.settle();
    assert_eq!(stage.view.heights(), [HEIGHT; 2]);
}

#[test]
fn a_tab_with_sound_can_be_muted() {
    let mut stage = Stage::new("https://example.com/");
    stage.settle();
    // Both have a cross, and the sign is left of it.
    let place = pos2(8.0 + WIDEST_TAB - 38.0, 22.0);
    let nothing: [Order; 0] = [];
    assert_eq!(stage.click(place, PointerButton::Primary), nothing);
    for (sound, is_muted) in [(Sound::Heard, true), (Sound::Muted, false)] {
        stage.shown.tabs[0].sound = sound;
        stage.settle();
        let orders = stage.click(place, PointerButton::Primary);
        assert_eq!(orders, [Order::MuteTab(1, is_muted)]);
    }
    // That tab stays behind.
    stage.shown.tabs[1].sound = Sound::Heard;
    stage.settle();
    let orders = stage.click(place + vec2(WIDEST_TAB, 0.0), PointerButton::Primary);
    assert_eq!(orders, [Order::MuteTab(2, true)]);
    // Without room for it, the sign is only there to see.
    stage.shown.tabs[0].is_pinned = true;
    stage.settle();
    let orders = stage.click(pos2(28.0, 22.0), PointerButton::Primary);
    assert!(!orders.contains(&Order::MuteTab(1, false)));
}

#[test]
fn a_tab_that_listens_can_be_stopped() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs[0].capture = Some(super::Capture::Both);
    let first = pos2(8.0 + WIDEST_TAB - 38.0, 22.0);
    // With sound, that has the first place.
    for (sound, place) in [
        (Sound::None, first),
        (Sound::Heard, first - vec2(22.0, 0.0)),
    ] {
        stage.shown.tabs[0].sound = sound;
        stage.settle();
        let orders = stage.click(place, PointerButton::Primary);
        assert_eq!(orders, [Order::StopCaptures(1)]);
    }
}

#[test]
fn a_folded_group_shows_what_its_tabs_use() {
    use super::Capture::{self, Both, Camera, Microphone};
    let mut stage = with_group("Trip", 2..=3);
    let next_to_group = |stage: &mut Stage| find(&stage.settle(), "Four").rect.left();
    stage.shown.tabs[1].capture = Some(Camera);
    stage.shown.tabs[2].capture = Some(Microphone);
    stage.shown.groups[0].is_folded = true;
    let with_sign = next_to_group(&mut stage);
    for tab in &mut stage.shown.tabs {
        tab.capture = None;
    }
    assert!(next_to_group(&mut stage) < with_sign);
    assert_eq!(Capture::all([Camera, Microphone, Camera]), Some(Both));
    assert_eq!(Capture::all([Camera, Camera]), Some(Camera));
}

#[test]
fn a_tab_without_room_shows_that_it_listens() {
    let mut stage = Stage::new("https://example.com/");
    stage.shown.tabs = (1..=60).map(|number| tab(number, "Tab")).collect();
    stage.shown.tabs[39].capture = Some(super::Capture::Microphone);
    stage.settle();
    let sign = pos2(1000.0 - 8.0 - 32.0 - 4.0 - 42.0, 22.0);
    let orders = stage.click(sign, PointerButton::Primary);
    assert_eq!(orders, [Order::ShowTab(40)]);
    // Now it has its own.
    stage.settle();
    let orders = stage.click(sign, PointerButton::Primary);
    assert!(!orders.contains(&Order::ShowTab(40)), "{orders:?}");
    // The last tab can still be closed.
    stage.shown.front = 60;
    stage.settle();
    let orders = stage.click(sign + vec2(25.0, 0.0), PointerButton::Primary);
    assert_eq!(orders, [Order::CloseTab(60)]);
}

#[test]
fn the_bar_makes_room_until_the_person_types_there() {
    let mut stage = Stage::new("https://example.com/");
    stage.settle();
    assert_eq!(stage.view.hidden(), 0.0);
    stage.shown.is_away = true;
    stage.input(Vec::new());
    stage.input(Vec::new());
    assert!((0.0..HEIGHT / 2.0).contains(&stage.view.hidden()));
    stage.settle();
    assert_eq!(stage.view.hidden(), HEIGHT);
    stage.view.edit("example.com");
    stage.settle();
    assert_eq!(stage.view.hidden(), 0.0);
    stage.view.leave();
    stage.settle();
    assert_eq!(stage.view.hidden(), HEIGHT);
    // The words to look for are there as long as their places in the page.
    stage.view.search();
    stage.settle();
    assert_eq!(stage.view.hidden(), 0.0);
}
