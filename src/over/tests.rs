//! Answers as a person does, without a window.

use egui::epaint::Shape;
use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, pos2, vec2};

use super::calendar::Calendar;
use super::view::{
    self, Answer, Bookmark, Choices, Collection, Color, Deed, Field, Files, Line, List, NameForm,
    Named, Page, Places, Question, Row, Spot, Start, What, Wish,
};

use jiff::civil::date;
use servo_constellation_traits::{DateKind, DateRequest};

use crate::bar::{Capture, Order};
use crate::settings::{Colors, Settings};

const ROOM: Rect = Rect::from_min_max(pos2(0.0, 90.0), pos2(1000.0, 700.0));

struct Stage {
    context: egui::Context,
    what: What,
    ready: f32,
    time: f64,
    place: Rect,
}

fn texts(shape: &Shape, found: &mut Vec<(String, Rect)>) {
    match shape {
        Shape::Text(text) => found.push((text.galley.text().into(), text.visual_bounding_rect())),
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, found)),
        _ => {}
    }
}

impl Stage {
    fn new(what: What) -> Self {
        let mut stage = Self {
            context: view::new_context(false),
            what,
            ready: 1.0,
            time: 0.0,
            place: Rect::ZERO,
        };
        for _ in 0..3 {
            assert_eq!(stage.pass(vec![]).0, None);
        }
        stage
    }

    fn pass(&mut self, events: Vec<Event>) -> (Option<Answer>, Vec<(String, Rect)>) {
        self.time += 0.05;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_max(Pos2::ZERO, ROOM.max)),
            time: Some(self.time),
            focused: true,
            events,
            ..RawInput::default()
        };
        let (output, place, answer) =
            view::show(&self.context, input, &mut self.what, ROOM, self.ready, true);
        self.place = place;
        let mut found = Vec::new();
        for shape in &output.shapes {
            texts(&shape.shape, &mut found);
        }
        output.drop_without_applying_deltas();
        (answer, found)
    }

    fn key(&mut self, key: Key) -> Option<Answer> {
        let event = |pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let answer = self.pass(vec![event(true)]).0;
        answer.or(self.pass(vec![event(false)]).0)
    }

    fn write(&mut self, text: &str) -> Option<Answer> {
        self.pass(vec![Event::Text(text.into())]).0
    }

    fn select_all(&mut self) {
        let event = Event::Key {
            key: Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        };
        self.pass(vec![event]);
    }

    /// The center of the first text that starts like this.
    fn find(&mut self, wanted: &str) -> Pos2 {
        let found = self.pass(vec![]).1;
        let text = found.iter().find(|(text, _)| text.starts_with(wanted));
        text.unwrap_or_else(|| panic!("no {wanted} in {found:?}"))
            .1
            .center()
    }

    fn click(&mut self, wanted: &str) -> Option<Answer> {
        let at = self.find(wanted);
        self.click_at(at)
    }

    fn click_at(&mut self, at: Pos2) -> Option<Answer> {
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.pass(vec![Event::PointerMoved(at)]);
        let answer = self.pass(vec![button(true)]).0;
        answer.or(self.pass(vec![button(false)]).0)
    }
}

fn list(several: bool) -> What {
    let choice = |key: usize, text: &str| Line::Choice {
        key,
        text: text.into(),
        is_enabled: text != "Blue",
        is_inset: false,
    };
    let lines = vec![
        choice(0, "Red"),
        choice(1, "Blue"),
        Line::Heading("Others".into()),
        choice(2, "Gray"),
        choice(3, "Green"),
    ];
    let beside = Rect::from_min_size(pos2(100.0, 200.0), vec2(150.0, 20.0));
    What::List(List::new(lines, vec![0], several, beside))
}

fn question(fields: Vec<Field>, no: Option<&'static str>) -> What {
    What::Question(Question {
        title: "example.com says".into(),
        text: "Really?".into(),
        fields,
        yes: "OK",
        no,
        ..Question::default()
    })
}

#[test]
fn a_list_can_be_used_with_the_keys() {
    let picked = |key| Some(Answer::Picked(vec![key]));
    let mut stage = Stage::new(list(false));
    // Past the one that can't be chosen, and the heading.
    assert_eq!(stage.key(Key::ArrowDown), None);
    assert_eq!(stage.key(Key::Enter), picked(2));

    let mut stage = Stage::new(list(false));
    stage.write("g");
    stage.write("r");
    stage.write("e");
    assert_eq!(stage.key(Key::Enter), picked(3));

    let mut stage = Stage::new(list(false));
    stage.key(Key::End);
    assert_eq!(stage.key(Key::Enter), picked(3));
    assert_eq!(Stage::new(list(false)).key(Key::Escape), Some(Answer::No));
}

#[test]
fn a_list_can_be_used_with_the_mouse() {
    let mut stage = Stage::new(list(false));
    assert_eq!(stage.place.left_top(), pos2(100.0, 220.0));
    assert_eq!(stage.click("Blue"), None);
    assert_eq!(stage.click("Others"), None);
    assert_eq!(stage.click("Gray"), Some(Answer::Picked(vec![2])));
}

#[test]
fn a_list_can_take_several() {
    let mut stage = Stage::new(list(true));
    assert_eq!(stage.click("Green"), None);
    assert_eq!(stage.click("Red"), None);
    assert_eq!(stage.key(Key::Escape), Some(Answer::Picked(vec![3])));
}

#[test]
fn a_box_stays_inside_the_page() {
    for beside in [
        Rect::from_min_size(pos2(980.0, 680.0), vec2(300.0, 20.0)),
        Rect::from_min_size(pos2(-500.0, -900.0), vec2(10.0, 10.0)),
        Rect::from_min_size(pos2(f32::MAX, 0.0), vec2(9000.0, 9000.0)),
    ] {
        let lines = (0..500).map(|key| Line::Choice {
            key,
            text: "x".repeat(200),
            is_enabled: true,
            is_inset: false,
        });
        let list = List::new(lines.collect(), vec![450], false, beside);
        let mut stage = Stage::new(What::List(list));
        assert!(ROOM.contains_rect(stage.place), "{:?}", stage.place);
        // The chosen one is in sight, though it's far down.
        assert_eq!(stage.key(Key::Enter), Some(Answer::Picked(vec![450])));
    }
}

#[test]
fn a_color_can_be_chosen_or_written() {
    let red = egui::Color32::from_rgb(200, 0, 0);
    let beside = Rect::from_min_size(pos2(100.0, 200.0), vec2(60.0, 20.0));
    let mut stage = Stage::new(What::Color(Color::new(red, beside)));
    assert!(ROOM.contains_rect(stage.place), "{:?}", stage.place);
    let chosen = |stage: &Stage| match &stage.what {
        What::Color(color) => color.chosen(),
        _ => unreachable!(),
    };
    assert_eq!(chosen(&stage), red);
    // The lower right corner of the shades is black, and the red comes back above it.
    let shades = Rect::from_min_size(stage.place.min + vec2(20.0, 16.0), vec2(252.0, 150.0));
    stage.click_at(shades.right_bottom() - vec2(2.0, 1.0));
    assert!(chosen(&stage).r() < 50);
    stage.click_at(shades.right_top() + vec2(-1.0, 1.0));
    assert!(chosen(&stage).r() > 250 && chosen(&stage).g() < 50);
    let field = stage.find("#");
    stage.click_at(field);
    stage.select_all();
    stage.write("#12ab");
    assert!(chosen(&stage).r() > 250);
    stage.write("F0");
    assert_eq!(chosen(&stage), egui::Color32::from_rgb(0x12, 0xab, 0xf0));
    assert_eq!(stage.key(Key::Enter), Some(Answer::Yes));
}

/// It is the last day of 2026, at 13:37.
fn calendar(kind: DateKind, now: &str, least: &str, most: &str) -> Stage {
    let request = DateRequest {
        kind,
        now: now.into(),
        least: least.into(),
        most: most.into(),
    };
    let beside = Rect::from_min_size(pos2(100.0, 200.0), vec2(150.0, 20.0));
    let now = date(2026, 12, 31).at(13, 37, 42, 0);
    let stage = Stage::new(What::Date(Calendar::at(&request, beside, now)));
    let What::Date(calendar) = &stage.what else {
        unreachable!()
    };
    // The place beside the field is worked out with this.
    let height = calendar.size().y;
    assert!(
        (stage.place.height() - height).abs() < 2.0,
        "{:?}",
        stage.place
    );
    assert!(ROOM.contains_rect(stage.place), "{:?}", stage.place);
    stage
}

fn chosen(stage: &Stage) -> Option<String> {
    match &stage.what {
        What::Date(calendar) => calendar.chosen(),
        _ => unreachable!(),
    }
}

#[test]
fn a_day_can_be_chosen() {
    let mut stage = calendar(DateKind::Date, "", "", "");
    stage.find("December 2026");
    assert_eq!(stage.click("15"), Some(Answer::Yes));
    assert_eq!(chosen(&stage).unwrap(), "2026-12-15");

    // Back to a year of birth.
    let mut stage = calendar(DateKind::Date, "2024-02-29", "", "");
    assert_eq!(stage.click("February 2024"), None);
    assert_eq!(stage.click("2024"), None);
    let before = pos2(stage.place.left() + 36.0, stage.place.top() + 32.0);
    for _ in 0..3 {
        assert_eq!(stage.click_at(before), None);
    }
    for (step, answer) in [("1987", None), ("Jul", None), ("31", Some(Answer::Yes))] {
        assert_eq!(stage.click(step), answer, "{step}");
    }
    assert_eq!(chosen(&stage).unwrap(), "1987-07-31");

    let mut stage = calendar(DateKind::Date, "2026-12-15", "", "");
    assert_eq!(stage.click("Clear"), Some(Answer::Yes));
    assert_eq!(chosen(&stage).unwrap(), "");
}

#[test]
fn only_days_within_the_limits_can_be_chosen() {
    let mut stage = calendar(DateKind::Date, "", "2027-01-10", "2027-01-20");
    stage.find("January 2027");
    for day in ["9", "21"] {
        assert_eq!(stage.click(day), None);
    }
    assert_eq!(stage.click("20"), Some(Answer::Yes));
    assert_eq!(stage.key(Key::ArrowRight), None);
    assert_eq!(chosen(&stage).unwrap(), "2027-01-20");
}

#[test]
fn a_date_can_be_written() {
    let mut stage = calendar(DateKind::Date, "", "", "");
    let field = stage.find("2026-12-31");
    stage.click_at(field);
    stage.write("2025-02-30");
    // There is no such day, so it stays open.
    assert_eq!(stage.key(Key::Enter), None);
    stage.select_all();
    stage.write("2025-02-28");
    assert_eq!(stage.key(Key::Enter), Some(Answer::Yes));
    assert_eq!(chosen(&stage).unwrap(), "2025-02-28");
    assert_eq!(stage.key(Key::Escape), Some(Answer::No));
}

#[test]
fn the_arrow_keys_go_through_days_and_times() {
    let mut stage = calendar(DateKind::Date, "2026-12-31", "", "");
    stage.key(Key::ArrowRight);
    stage.key(Key::ArrowDown);
    assert_eq!(chosen(&stage).unwrap(), "2027-01-08");
    stage.find("January 2027");
    let mut stage = calendar(DateKind::Time, "23:59", "", "");
    stage.key(Key::ArrowRight);
    assert_eq!(chosen(&stage).unwrap(), "00:00");
    stage.key(Key::ArrowUp);
    assert_eq!(chosen(&stage).unwrap(), "23:00");
}

#[test]
fn months_weeks_and_times_can_be_chosen() {
    let mut stage = calendar(DateKind::Month, "", "", "");
    assert_eq!(stage.click("Mar"), Some(Answer::Yes));
    assert_eq!(chosen(&stage).unwrap(), "2026-03");

    // The last week of 2026 ends in the next year.
    let mut stage = calendar(DateKind::Week, "", "", "");
    assert_eq!(stage.click("31"), Some(Answer::Yes));
    assert_eq!(chosen(&stage).unwrap(), "2026-W53");
    let stage = calendar(DateKind::Week, "2026-W53", "", "");
    assert_eq!(chosen(&stage).unwrap(), "2026-W53");

    let mut stage = calendar(DateKind::Time, "", "", "");
    assert_eq!(stage.click("07"), None);
    assert_eq!(chosen(&stage).unwrap(), "07:00");
    assert_eq!(stage.click("55"), None);
    assert_eq!(chosen(&stage).unwrap(), "07:55");
    assert_eq!(stage.click("Use"), Some(Answer::Yes));

    // Both belong to it, so a day isn't enough.
    let mut stage = calendar(DateKind::DatetimeLocal, "2026-12-01T10:20:30", "", "");
    assert_eq!(stage.click("24"), None);
    assert_eq!(chosen(&stage).unwrap(), "2026-12-24T10:20:30");
}

#[test]
fn odd_dates_from_a_page_do_no_harm() {
    let kinds = [
        DateKind::Date,
        DateKind::DatetimeLocal,
        DateKind::Month,
        DateKind::Time,
        DateKind::Week,
    ];
    for kind in kinds {
        for text in [
            "x",
            "0001-01-01",
            "9999-12-31",
            "9999-12",
            "9999-W52",
            "-0001-01-01",
            "€",
        ] {
            let mut stage = calendar(kind, text, text, text);
            for key in [
                Key::ArrowUp,
                Key::ArrowDown,
                Key::ArrowDown,
                Key::ArrowRight,
            ] {
                stage.key(key);
            }
            let corner = stage.place.right_top();
            for _ in 0..3 {
                stage.click_at(corner + vec2(-36.0, 32.0));
                stage.click_at(corner + vec2(-150.0, 32.0));
            }
        }
    }
}

#[test]
fn a_question_is_partly_over_the_bar() {
    let stage = Stage::new(question(vec![], None));
    assert!(stage.place.top() < ROOM.top());
}

#[test]
fn a_question_can_be_answered() {
    let mut stage = Stage::new(question(vec![], Some("Cancel")));
    assert_eq!(stage.click("Cancel"), Some(Answer::No));
    assert_eq!(stage.click("OK"), Some(Answer::Yes));
    let mut stage = Stage::new(question(vec![], Some("Cancel")));
    assert_eq!(stage.key(Key::Enter), Some(Answer::Yes));
    assert_eq!(stage.key(Key::Escape), Some(Answer::No));
}

#[test]
fn nothing_is_answered_before_it_can_be_read() {
    let mut stage = Stage::new(question(vec![], Some("Cancel")));
    stage.ready = 0.9;
    assert_eq!(stage.key(Key::Enter), None);
    assert_eq!(stage.key(Key::Escape), None);
    assert_eq!(stage.click("OK"), None);
    let mut stage = Stage::new(list(false));
    stage.ready = 0.9;
    assert_eq!(stage.key(Key::Enter), None);
    assert_eq!(stage.click("Gray"), None);
}

#[test]
fn a_question_takes_text() {
    let field = |name, is_secret| Field {
        name,
        text: String::new(),
        is_secret,
    };
    let fields = vec![field("User name", false), field("Password", true)];
    let mut stage = Stage::new(question(fields, Some("Cancel")));
    stage.write("me");
    assert_eq!(stage.key(Key::Tab), None);
    stage.write("secret");
    let found = stage.pass(vec![]).1;
    assert!(found.iter().any(|(text, _)| text == "me"));
    assert!(!found.iter().any(|(text, _)| text.contains("secret")));
    assert_eq!(stage.key(Key::Enter), Some(Answer::Yes));
    let What::Question(question) = &stage.what else {
        unreachable!()
    };
    let written: Vec<_> = question.fields.iter().map(|field| &*field.text).collect();
    assert_eq!(written, ["me", "secret"]);
}

#[test]
fn a_note_stays_inside_the_page() {
    let context = view::new_context(true);
    let sign = Spot::Sign(Capture::Both);
    let spots = [Spot::Top, Spot::Corner, Spot::At(pos2(995.0, 695.0)), sign];
    for spot in spots {
        for text in ["https://example.com/", &"long ".repeat(300)] {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_max(Pos2::ZERO, ROOM.max)),
                ..RawInput::default()
            };
            let (output, place) = view::show_note(&context, input, text, spot, ROOM);
            output.drop_without_applying_deltas();
            assert!(ROOM.contains_rect(place), "{spot:?} {place:?}");
        }
    }
}

#[test]
fn saved_files_can_be_opened_but_programs_only_shown() {
    let row = |number, name: &str| Row {
        number,
        name: name.into(),
        about: "4 bytes".into(),
        part: Some(0.5),
        is_arriving: number == 3,
        is_saved: number != 3,
        is_program: number == 2,
    };
    let name = format!("{}.pdf", "long ".repeat(50));
    let rows = vec![row(3, &name), row(2, "a.exe")];
    let corner = pos2(990.0, 94.0);
    let beside = Rect::from_min_max(corner, corner);
    let mut stage = Stage::new(What::Files(Files { rows, beside }));
    assert!(ROOM.contains_rect(stage.place));
    let texts = stage.pass(vec![]).1;
    let has = |wanted: &str| texts.iter().any(|(text, _)| text == wanted);
    assert!(!has("Open") && has("Remove from list"));
    let name = texts.iter().find(|(text, _)| text.contains('…')).unwrap();
    assert!(name.0.ends_with(" long .pdf") && stage.place.contains_rect(name.1));
    let answer = |number, deed| Some(Answer::File(number, deed));
    assert_eq!(stage.click("Stop"), answer(3, Deed::Stop));
    assert_eq!(stage.click("Show in folder"), answer(2, Deed::Show));
    let What::Files(files) = &mut stage.what else {
        unreachable!()
    };
    files.rows = vec![row(1, "a.pdf")];
    assert_eq!(stage.click("Open"), answer(1, Deed::Open));
    stage.ready = 0.5;
    assert_eq!(stage.click("Open"), None);
    stage.ready = 1.0;
    assert_eq!(stage.key(Key::Escape), Some(Answer::No));
}

#[test]
fn the_enter_key_alone_is_no_risky_yes() {
    for (is_risky, answer) in [(false, Some(Answer::Yes)), (true, None)] {
        let mut stage = Stage::new(What::Question(Question {
            title: "Really?".into(),
            yes: "Keep",
            no: Some("Delete"),
            is_risky,
            ..Question::default()
        }));
        assert_eq!(stage.key(Key::Enter), answer);
        assert_eq!(stage.click("Keep"), Some(Answer::Yes));
    }
}

#[test]
fn pages_can_be_looked_for_opened_and_forgotten() {
    let page = |address: &str, title: &str| Page {
        address: format!("https://{address}"),
        link: address.into(),
        title: title.into(),
        about: "2 hours ago".into(),
    };
    let corner = pos2(990.0, 94.0);
    let mut stage = Stage::new(What::Places(Places {
        kind: Collection::History,
        is_private: false,
        warning: Some("This is gone soon.".into()),
        words: String::new(),
        state: None,
        rows: vec![page("news.test", "News"), page("net.test", "")],
        count: 5,
        is_sure: false,
        has_imported: false,
        removes_imported: false,
        imported: None,
        has_bar: false,
        beside: Rect::from_min_max(corner, corner),
    }));
    assert!(ROOM.contains_rect(stage.place));
    let answer = |wish| Some(Answer::Page(wish));
    let address = |name: &str| format!("https://{name}");
    let open = answer(Wish::Open(address("news.test")));
    assert_eq!(stage.click("News"), open);
    // The cross at the end of the second one.
    let below = stage.find("net.test");
    let cross = pos2(stage.place.right() - 32.0, below.y);
    let remove = answer(Wish::Remove(address("net.test")));
    assert_eq!(stage.click_at(cross), remove);
    assert_eq!(
        stage.click("Forget the last hour"),
        answer(Wish::ForgetHour)
    );
    assert_eq!(stage.click("Forget everything"), None);
    let sure = "Click again to forget everything";
    assert_eq!(stage.click(sure), answer(Wish::ForgetAll));

    // The field has the keyboard from the start.
    stage.pass(vec![Event::Text("ne".into())]);
    // Nobody can know which one was meant.
    assert_eq!(stage.key(Key::Enter), None);
    let What::Places(places) = &mut stage.what else {
        unreachable!()
    };
    assert_eq!(places.words, "ne");
    places.rows.pop();
    assert_eq!(stage.key(Key::Enter), open);
    assert_eq!(stage.key(Key::Escape), Some(Answer::No));
}

#[test]
fn bookmarks_can_come_from_another_browser() {
    let corner = pos2(990.0, 94.0);
    let list = |kind, is_private| {
        Stage::new(What::Places(Places {
            kind,
            is_private,
            warning: None,
            words: String::new(),
            state: None,
            rows: Vec::new(),
            count: 0,
            is_sure: false,
            has_imported: false,
            removes_imported: false,
            imported: None,
            has_bar: false,
            beside: Rect::from_min_max(corner, corner),
        }))
    };
    let mut stage = list(Collection::Bookmarks, false);
    assert_eq!(stage.click("Import from another browser"), None);
    let import = Some(Answer::Page(Wish::Import));
    assert_eq!(stage.click("Choose the exported file"), import);
    stage.find("Import from another browser");
    let switch = Some(Answer::Do(Order::SwitchMarks));
    assert_eq!(stage.click("Show the bookmark bar"), switch);
    let What::Places(places) = &mut stage.what else {
        unreachable!()
    };
    places.imported = Some("Added 2 bookmarks.".into());
    places.rows = vec![Page {
        address: "https://news.test/".into(),
        link: "news.test".into(),
        title: "News".into(),
        about: "Work, just now".into(),
    }];
    stage.find("Added 2 bookmarks.");
    // The keyboard is on the link then, and not in the field.
    for _ in 0..4 {
        stage.key(Key::Tab);
    }
    assert_eq!(stage.key(Key::Enter), None);
    stage.find("Choose the exported file");
    let What::Places(places) = &mut stage.what else {
        unreachable!()
    };
    places.is_sure = false;
    places.has_imported = true;
    assert_eq!(stage.click("Remove imported bookmarks"), None);
    let remove = Some(Answer::Page(Wish::RemoveImported));
    let sure = "Click again to remove all that came from a file";
    assert_eq!(stage.click(sure), remove);
    stage.find("Remove imported bookmarks");
    let row = stage.find("news.test").y;
    for (away, wish) in [
        (60.0, Wish::Edit("https://news.test/".into())),
        (32.0, Wish::Remove("https://news.test/".into())),
    ] {
        let sign = pos2(stage.place.right() - away, row);
        assert_eq!(stage.click_at(sign), Some(Answer::Page(wish)));
    }
    for (kind, is_private) in [(Collection::History, false), (Collection::Bookmarks, true)] {
        let texts = list(kind, is_private).pass(vec![]).1;
        assert!(!texts.iter().any(|(text, _)| text.starts_with("Import")));
    }
}

/// Whoever has a website can put any names in front of it.
#[test]
fn the_website_of_a_page_stays_in_sight() {
    let corner = pos2(990.0, 94.0);
    let page = |title: &str| Page {
        address: format!("https://{title}.example/"),
        link: format!(
            "http://mybank.example.{}evil.example/a",
            "sign-in.".repeat(20)
        ),
        title: title.into(),
        about: "Just now".into(),
    };
    let mut stage = Stage::new(What::Places(Places {
        kind: Collection::Bookmarks,
        is_private: false,
        warning: None,
        words: String::new(),
        state: None,
        rows: vec![page("Bank"), page("")],
        count: 2,
        is_sure: false,
        has_imported: true,
        removes_imported: false,
        imported: None,
        has_bar: false,
        beside: Rect::from_min_max(corner, corner),
    }));
    let texts = stage.pass(vec![]).1;
    let cut = |text: &str| text.starts_with('…') && text.ends_with("sign-in.evil.example/a");
    assert_eq!(texts.iter().filter(|(text, _)| cut(text)).count(), 3);
}

#[test]
fn settings_are_changed_one_at_a_time() {
    let corner = pos2(990.0, 94.0);
    let mut stage = Stage::new(What::Settings(Choices {
        now: Settings {
            own_words: ["blorf".into()].into(),
            with_ads: ["a.example".into(), "b.example".into()].into(),
            ..Settings::default()
        },
        warning: None,
        site: Some("a.example".into()),
        is_default: Some(false),
        has_vault: true,
        beside: Rect::from_min_max(corner, corner),
    }));
    assert!(ROOM.contains_rect(stage.place));
    let mut settings = Settings {
        own_words: ["blorf".into()].into(),
        with_ads: ["a.example".into(), "b.example".into()].into(),
        ..Settings::default()
    };
    let set = |settings: &Settings| Some(Answer::Do(Order::Set(settings.clone())));
    settings.colors = Colors::Dark;
    assert_eq!(stage.click("Dark"), set(&settings));
    settings.zoom = 125;
    assert_eq!(stage.click("125%"), set(&settings));
    settings.keeps_history = false;
    assert_eq!(stage.click("Remember the pages"), set(&settings));
    settings.shows_bookmarks = true;
    assert_eq!(stage.click("Show the bookmark bar"), set(&settings));
    // Nothing is new now.
    assert_eq!(stage.click("125%"), None);
    assert_eq!(
        stage.click("Show history"),
        Some(Answer::Do(Order::ShowHistory))
    );

    let scroll = |stage: &mut Stage, by: f32| {
        stage.pass(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -by),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        }]);
        (0..20).for_each(|_| drop(stage.pass(vec![])));
    };
    scroll(&mut stage, 300.0);
    settings.checks_spelling = false;
    assert_eq!(stage.click("Underline words"), set(&settings));
    settings.own_words.clear();
    assert_eq!(stage.click("Remove"), set(&settings));
    scroll(&mut stage, 1000.0);
    assert_eq!(
        stage.click("Make RustyBrowser"),
        Some(Answer::Do(Order::BecomeDefault))
    );
    settings.with_ads.remove("a.example");
    assert_eq!(stage.click("Block again"), set(&settings));
    #[cfg(target_os = "linux")]
    {
        // The list is shorter now, and moves.
        (0..20).for_each(|_| drop(stage.pass(vec![])));
        settings.openh264 = false;
        assert_eq!(stage.click("Play MP4 videos"), set(&settings));
        stage.find("OpenH264 Video Codec provided by Cisco Systems, Inc.");
        let Some(Answer::Do(Order::Open(license))) = stage.click("License of OpenH264") else {
            panic!("the license should open");
        };
        assert!(license.ends_with("openh264-license.txt"));
    }

    // Nobody can have read it yet.
    stage.ready = 0.5;
    assert_eq!(stage.click("Light"), None);
    stage.ready = 1.0;
    assert_eq!(stage.pass(vec![]).0, None);
    assert_eq!(stage.key(Key::Escape), Some(Answer::No));
}

#[test]
fn a_group_gets_a_name_and_a_color() {
    let corner = pos2(990.0, 94.0);
    let mut stage = Stage::new(What::Name(NameForm {
        of: Named::Group {
            number: 9,
            color: 0,
        },
        name: "Old".into(),
        beside: Rect::from_min_max(corner, corner),
    }));
    assert!(ROOM.contains_rect(stage.place));
    stage.select_all();
    stage.write("Trip");
    let label = stage.find("Color");
    let green = pos2(stage.place.left(), label.y) + vec2(16.0 + 15.0 + 4.0 * 34.0, 28.0);
    assert_eq!(stage.click_at(green), None);
    let What::Name(NameForm { of, name, .. }) = &stage.what else {
        unreachable!()
    };
    assert!(matches!(of, Named::Group { color: 4, .. }));
    assert_eq!(name, "Trip");
    assert_eq!(stage.click("Done"), Some(Answer::Yes));
    assert_eq!(stage.key(Key::Enter), Some(Answer::Yes));
    assert_eq!(stage.key(Key::Escape), Some(Answer::No));
}

#[test]
fn a_bookmark_gets_a_name_and_a_folder() {
    let corner = pos2(990.0, 94.0);
    let mut stage = Stage::new(What::Bookmark(Bookmark {
        address: "https://news.test/".into(),
        link: "news.test".into(),
        is_new: true,
        name: "News".into(),
        folder: String::new(),
        folders: vec![
            "Home".into(),
            "Work".into(),
            "Work / Later".into(),
            "long ".repeat(20),
        ],
        warning: None,
        beside: Rect::from_min_max(corner, corner),
    }));
    assert!(ROOM.contains_rect(stage.place));
    fn parts(stage: &Stage) -> [&str; 2] {
        match &stage.what {
            What::Bookmark(it) => [&it.name, &it.folder],
            _ => unreachable!(),
        }
    }
    stage.find("Bookmark added");
    // The name has the keyboard from the start.
    stage.select_all();
    stage.write("Today");
    assert_eq!(stage.click("Work / Later"), None);
    assert_eq!(parts(&stage), ["Today", "Work / Later"]);
    let all = stage.pass(vec![]).1;
    let long = all.iter().find(|(text, _)| text.starts_with("long"));
    assert!(stage.place.contains_rect(long.unwrap().1));
    let folder = stage.find("No folder");
    assert_eq!(stage.click_at(folder), None);
    assert_eq!(parts(&stage), ["Today", ""]);

    // Only those that fit what the person writes are there.
    stage.click("Work");
    let field = stage.find("Folder") + vec2(20.0, 30.0);
    stage.click_at(field);
    stage.select_all();
    stage.write("ho");
    let texts = stage.pass(vec![]).1;
    let has = |name: &str| texts.iter().any(|(text, _)| text == name);
    assert!(has("Home") && !has("Work"));
    stage.write("bbies");
    assert_eq!(parts(&stage), ["Today", "hobbies"]);

    assert_eq!(stage.key(Key::Enter), Some(Answer::Yes));
    assert_eq!(stage.click("Done"), Some(Answer::Yes));
    let remove = Order::RemoveMark("https://news.test/".into());
    assert_eq!(stage.click("Remove"), Some(Answer::Do(remove)));
    assert_eq!(stage.key(Key::Escape), Some(Answer::No));
    // Going elsewhere loses nothing.
    assert_eq!(stage.what.leave(), Answer::Yes);
}

fn tile(name: &str) -> Page {
    Page {
        address: format!("https://{name}.example/"),
        link: format!("{name}.example"),
        title: format!("All about {name}"),
        about: String::new(),
    }
}

#[test]
fn an_empty_tab_leads_to_websites() {
    let names = ["a", "b", "c", "d", "e"];
    let mut stage = Stage::new(What::Start(Start {
        visited: names.iter().map(|name| tile(name)).collect(),
        marked: vec![tile("a")],
        ..Start::default()
    }));
    let open = |name: &str| Some(Answer::Page(Wish::Open(format!("https://{name}.example/"))));
    assert_eq!(stage.click("All about c"), open("c"));
    // The arrow down leads here from the address.
    let What::Start(start) = &mut stage.what else {
        unreachable!()
    };
    start.gets_keyboard = true;
    stage.pass(vec![]);
    assert_eq!(stage.key(Key::Enter), open("a"));
    assert_eq!(stage.key(Key::ArrowRight), None);
    assert_eq!(stage.key(Key::Enter), open("b"));

    // The cross is in the upper right corner, and bookmarks have none.
    let gone = Some(Answer::Page(Wish::Remove("https://a.example/".into())));
    let first = stage.place.min + vec2(4.0, 4.0 + 34.0);
    let wide = (stage.place.width() - 8.0 + 10.0) / 4.0 - 10.0;
    assert_eq!(stage.click_at(first + vec2(wide - 15.0, 15.0)), gone);
    let marked = first + vec2(0.0, 2.0 * 72.0 + 22.0 + 34.0);
    assert_eq!(stage.click_at(marked + vec2(wide - 15.0, 15.0)), open("a"));
}

#[test]
fn an_empty_tab_shows_what_fits() {
    let start = || Start {
        visited: ["a", "b", "c", "d", "e"].map(tile).into(),
        ..Start::default()
    };
    let mut what = What::Start(start());
    let context = view::new_context(false);
    let room = Rect::from_min_max(pos2(0.0, 90.0), pos2(300.0, 260.0));
    let input = RawInput {
        screen_rect: Some(Rect::from_min_max(Pos2::ZERO, room.max)),
        ..RawInput::default()
    };
    let (output, place, _) = view::show(&context, input, &mut what, room, 1.0, true);
    output.drop_without_applying_deltas();
    assert!(room.contains_rect(place), "{place:?}");
}

#[test]
fn open_tabs_can_be_found() {
    let corner = pos2(990.0, 94.0);
    let page = |number: &str, title: &str| Page {
        address: number.into(),
        link: format!("{title}.example"),
        title: title.into(),
        about: "Muted".into(),
    };
    let mut stage = Stage::new(What::Places(Places {
        kind: Collection::Tabs,
        is_private: false,
        warning: None,
        words: String::new(),
        state: None,
        rows: vec![page("7", "one"), page("12", "two")],
        count: 2,
        is_sure: false,
        has_imported: false,
        removes_imported: false,
        imported: None,
        has_bar: false,
        beside: Rect::from_min_max(corner, corner),
    }));
    let texts = stage.pass(vec![]).1;
    let others = ["Forget", "Import"];
    let is_other = |text: &str| others.iter().any(|other| text.starts_with(other));
    assert!(!texts.iter().any(|(text, _)| is_other(text)));
    let show = |number| Some(Answer::Do(Order::ShowTab(number)));
    assert_eq!(stage.click("two"), show(12));
    let row = stage.find("two.example").y;
    let cross = pos2(stage.place.right() - 32.0, row);
    let close = Some(Answer::Do(Order::CloseTab(12)));
    assert_eq!(stage.click_at(cross), close);
    // The first one that is left is meant.
    stage.click("Search");
    let enter = |pressed| Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    assert_eq!(stage.pass(vec![enter(true)]).0, show(7));
}
