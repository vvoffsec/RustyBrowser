//! Opens pages with fields for logins in the engine, without the browser's window. The test does what
//! the window does otherwise: it hears of the fields, fills them in and gets what is sent.
//!
//! It has its own `main`, because the engine starts this program again for each website. The first
//! argument can be a part of the names of the tests to run.

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use constellation::logins::{self, Field};
use servo::{
    DevicePoint, EventLoopWaker, InputEvent, JSValue, Key, KeyState, KeyboardEvent, LoadStatus,
    MouseButton, MouseButtonAction, MouseButtonEvent, MouseMoveEvent, NamedKey, Opts, Preferences,
    Servo, ServoBuilder, SoftwareRenderingContext, WebView, WebViewBuilder, WebViewDelegate,
    WebViewId,
};
use servo_constellation_traits::{Login, LoginPlaces, LoginToFill};
use url::Url;
use winit::dpi::PhysicalSize;

/// Longer than anything here takes on a slow computer.
const LONG: Duration = Duration::from_secs(120);

/// Every page starts with this. It writes down what reaches the window, so what bubbles, and tells
/// the main page what the mouse points at and where keys go.
const START: &str = r#"<!DOCTYPE html><script>
const log = [];
for (const name of ["input", "change"])
    addEventListener(name, ({ target, isTrusted }) => log.push([name, target.name, target.value, isTrusted].join(" ")));
const field = name => document.getElementsByName(name)[0];
let pointed, typed;
addEventListener("mousemove", ({ target }) => top.postMessage({ pointed: target.name }, "*"));
addEventListener("keydown", ({ target }) => top.postMessage({ typed: `${location.hostname} ${target.name}` }, "*"));
addEventListener("message", ({ data }) => {
    pointed = data.pointed ?? pointed;
    typed = data.typed ?? typed;
});
</script>"#;

const LOGIN: &str = r#"<form action=/sent>
    <input name=user><input name=pass type=password><button name=go>Go</button></form>"#;

type Test = fn(&Browser);

const TESTS: [(&str, Test); 18] = [
    ("a_form_is_filled_in_and_read", a_form_is_filled_in_and_read),
    (
        "a_page_can_ask_for_the_name_alone",
        a_page_can_ask_for_the_name_alone,
    ),
    ("fields_need_no_form", fields_need_no_form),
    (
        "a_sign_up_form_takes_a_new_password",
        a_sign_up_form_takes_a_new_password,
    ),
    (
        "the_old_password_stays_when_there_is_a_new_one",
        the_old_password_stays_when_there_is_a_new_one,
    ),
    (
        "a_new_password_only_goes_where_nobody_can_read_it",
        a_new_password_only_goes_where_nobody_can_read_it,
    ),
    (
        "a_page_can_change_while_it_gets_a_new_password",
        a_page_can_change_while_it_gets_a_new_password,
    ),
    (
        "a_password_only_goes_where_nobody_can_read_it",
        a_password_only_goes_where_nobody_can_read_it,
    ),
    (
        "only_fields_that_are_still_there_are_filled_in",
        only_fields_that_are_still_there_are_filled_in,
    ),
    (
        "a_page_that_was_left_gets_nothing",
        a_page_that_was_left_gets_nothing,
    ),
    (
        "a_login_is_read_before_the_page_clears_it",
        a_login_is_read_before_the_page_clears_it,
    ),
    ("scripts_can_send_a_form", scripts_can_send_a_form),
    (
        "a_form_with_mistakes_is_not_sent",
        a_form_with_mistakes_is_not_sent,
    ),
    (
        "a_frame_names_the_page_around_it",
        a_frame_names_the_page_around_it,
    ),
    (
        "a_frame_of_another_website_says_nothing",
        a_frame_of_another_website_says_nothing,
    ),
    ("other_fields_say_nothing", other_fields_say_nothing),
    (
        "a_click_in_a_field_with_the_focus_says_so_again",
        a_click_in_a_field_with_the_focus_says_so_again,
    ),
    (
        "a_page_can_change_while_it_is_filled_in",
        a_page_can_change_while_it_is_filled_in,
    ),
];

/// What the window hears of a tab.
enum Said {
    Field(Field),
    /// The page with the field is gone.
    Gone,
    /// The origins, the user name and the password.
    Sent(Vec<String>, String, String),
}

struct Browser {
    servo: Servo,
    context: Rc<SoftwareRenderingContext>,
    said: Receiver<(WebViewId, Said)>,
    port: u16,
}

struct Tab<'a> {
    browser: &'a Browser,
    page: WebView,
}

struct Delegate;

impl WebViewDelegate for Delegate {
    fn notify_new_frame_ready(&self, page: WebView) {
        page.paint();
    }
}

#[derive(Clone)]
struct NoWaker;

impl EventLoopWaker for NoWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {}
}

impl Browser {
    fn start() -> Self {
        let context = SoftwareRenderingContext::new(PhysicalSize::new(600, 400)).unwrap();
        let (sender, said) = channel();
        logins::listen(move |tab| {
            let all = logins::take_sent(tab);
            if all.is_empty() {
                let heard = logins::field_in(tab).map_or(Said::Gone, Said::Field);
                let _ = sender.send((tab, heard));
            }
            for sent in all {
                let login = &sent.login;
                let (username, password) = (login.username.clone(), login.password.clone());
                let _ = sender.send((tab, Said::Sent(sent.origins, username, password)));
            }
        });
        let servo = ServoBuilder::default()
            .opts(Opts {
                multiprocess: true,
                temporary_storage: true,
                ..Opts::default()
            })
            .preferences(Preferences {
                network_http_disk_cache: "off".into(),
                // A click counts for as long as a slow computer needs.
                dom_transient_activation_duration_ms: 3_600_000,
                ..Preferences::default()
            })
            .event_loop_waker(Box::new(NoWaker))
            .build();
        Self {
            servo,
            context: Rc::new(context),
            said,
            port: serve(),
        }
    }

    fn origin(&self, host: &str) -> String {
        format!("http://{host}:{}", self.port)
    }

    /// The address of a page with this in it. `localhost` and `127.0.0.1` are different websites.
    fn address(&self, host: &str, content: &str) -> Url {
        let query = [("page", format!("{START}{content}"))];
        Url::parse_with_params(&self.origin(host), query).unwrap()
    }

    /// Drop the tab before the next one is opened: they are drawn at the same place, and the mouse is
    /// in only one of them.
    fn open(&self, content: &str) -> Tab<'_> {
        let page = WebViewBuilder::new(&self.servo, self.context.clone())
            .delegate(Rc::new(Delegate))
            .url(self.address("127.0.0.1", content))
            .build();
        page.show();
        page.set_focused(true);
        let tab = Tab {
            browser: self,
            page,
        };
        tab.wait_until_loaded();
        tab
    }

    fn wait<T>(&self, what: &str, find: impl Fn() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            self.servo.spin_event_loop();
            if let Some(found) = find() {
                return found;
            }
            assert!(start.elapsed() < LONG, "{what} took too long");
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Tab<'_> {
    fn wait_until_loaded(&self) {
        self.browser.wait("the page", || {
            (self.page.load_status() == LoadStatus::Complete).then_some(())
        });
    }

    fn run(&self, script: &str) -> String {
        let result = Rc::new(RefCell::new(None));
        let answer = result.clone();
        self.page
            .evaluate_javascript(format!("String({script})"), move |value| {
                *answer.borrow_mut() = Some(value);
            });
        match self.browser.wait("a script", || result.borrow_mut().take()) {
            Ok(JSValue::String(text)) => text,
            other => panic!("{script}: {other:?}"),
        }
    }

    /// Waits until this script gives this text.
    fn expect(&self, script: &str, expected: &str) {
        let start = Instant::now();
        loop {
            let now = self.run(script);
            if now == expected {
                return;
            }
            assert!(
                start.elapsed() < LONG,
                "{script}: {now} instead of {expected}"
            );
        }
    }

    fn click(&self, name: &str) {
        self.click_through(name, name);
    }

    /// Clicks where this element is, and where another one can be that is in a frame.
    fn click_through(&self, name: &str, target: &str) {
        let place = self.run(&format!(
            "(({{ x, y, width, height }}) => [x + width / 2, y + height / 2])(field('{name}').getBoundingClientRect())"
        ));
        let (x, y) = place.split_once(',').unwrap();
        let point = DevicePoint::new(x.parse().unwrap(), y.parse().unwrap()).into();
        // Clicks go to what is drawn, and that comes a bit later than the page. A page hears nothing
        // of a mouse that stays where it is.
        self.run("pointed = ''");
        let away = MouseMoveEvent::new(DevicePoint::new(599.0, 399.0).into());
        let start = Instant::now();
        while self.run("pointed") != target {
            assert!(start.elapsed() < LONG, "{target} wasn't drawn");
            for event in [away, MouseMoveEvent::new(point)] {
                self.page.notify_input_event(InputEvent::MouseMove(event));
            }
        }
        for action in [MouseButtonAction::Down, MouseButtonAction::Up] {
            let event = MouseButtonEvent::new(action, MouseButton::Primary, point);
            self.page.notify_input_event(InputEvent::MouseButton(event));
        }
    }

    fn press(&self, key: NamedKey) {
        for state in [KeyState::Down, KeyState::Up] {
            let event = KeyboardEvent::from_state_and_key(state, Key::Named(key));
            self.page.notify_input_event(InputEvent::Keyboard(event));
        }
    }

    /// Keys may still go to another page for a moment after a click.
    fn wait_for_keys(&self, target: &str) {
        let start = Instant::now();
        while self.run("typed") != target {
            assert!(start.elapsed() < LONG, "{target} gets no keys");
            self.press(NamedKey::Shift);
        }
    }

    fn press_enter(&self) {
        self.press(NamedKey::Enter);
    }

    /// The next thing that this tab says.
    fn said(&self) -> Said {
        self.browser.wait("news of a login", || {
            let mut news = self.browser.said.try_iter();
            news.find_map(|(tab, said)| (tab == self.page.id()).then_some(said))
        })
    }

    fn field(&self) -> Field {
        match self.said() {
            Said::Field(field) => field,
            Said::Gone => panic!("the page is gone"),
            Said::Sent(..) => panic!("a login was sent instead"),
        }
    }

    fn assert_sent(&self, username: &str, password: &str) {
        match self.said() {
            Said::Sent(_, name, word) => assert_eq!((&*name, &*word), (username, password)),
            Said::Field(_) => panic!("another field instead of {username}"),
            Said::Gone => panic!("the page is gone, without {username}"),
        }
    }

    /// Also shows that nothing else was said before.
    fn assert_gone(&self) {
        assert!(matches!(self.said(), Said::Gone));
    }

    fn fill(&self, field: &Field, username: &str, password: &str) -> bool {
        self.give(field, username, password, false)
    }

    fn fill_new(&self, field: &Field, password: &str) -> bool {
        self.give(field, "", password, true)
    }

    fn give(&self, field: &Field, username: &str, password: &str, is_new: bool) -> bool {
        let login = Login {
            username: username.into(),
            password: password.into(),
        };
        logins::fill(self.page.id(), field, LoginToFill { login, is_new })
    }

    /// Waits until the page is done with everything that was filled in before. For this, it needs a
    /// form with nothing but a password that is called `last`. Its process takes what has arrived
    /// together in any order, so once isn't enough.
    fn finish(&self) {
        self.click("last");
        let field = self.field();
        for password in ["one", "two"] {
            assert!(self.fill(&field, "", password));
            self.expect("field('last').value", password);
        }
    }
}

fn places(has_saved: bool, longest_new: Option<u32>) -> LoginPlaces {
    LoginPlaces {
        has_saved,
        longest_new,
    }
}

const LAST: &str = "<form><input name=last type=password></form>";

fn a_form_is_filled_in_and_read(browser: &Browser) {
    let tab = browser.open(LOGIN);
    tab.click("pass");
    let field = tab.field();
    assert_eq!(field.origins, [browser.origin("127.0.0.1")]);
    assert_eq!(field.places, places(true, Some(u32::MAX)));

    assert!(tab.fill(&field, "me", "secret"));
    tab.expect(
        "log",
        "input user me true,change user me true,input pass secret true,change pass secret true",
    );
    assert_eq!(tab.run("document.activeElement.name"), "pass");
    // The person may choose another one.
    assert!(tab.fill(&field, "other", "hidden"));
    tab.expect("log.length", "8");

    // The field for the name belongs to it too.
    tab.click("user");
    let field = tab.field();
    assert!(tab.fill(&field, "", "new"));
    tab.expect("field('pass').value", "new");
    assert_eq!(tab.run("field('user').value"), "other");
    // Nothing comes a second time when a field loses the focus.
    assert_eq!(tab.run("log.length"), "10");

    tab.click("go");
    tab.assert_sent("other", "new");
    tab.assert_gone();
}

fn a_page_can_ask_for_the_name_alone(browser: &Browser) {
    let tab = browser.open("<form action=/sent><input name=user autocomplete='section-a USERNAME'><button name=go>Go</button></form>");
    tab.click("user");
    let field = tab.field();
    assert_eq!(field.places, places(true, None));
    assert!(tab.fill_new(&field, "made up"));
    assert!(tab.fill(&field, "me", "secret"));
    tab.expect("log", "input user me true,change user me true");
    tab.click("go");
    // The next page may ask for the password.
    tab.assert_sent("me", "");
    tab.assert_gone();
    drop(tab);

    // Nothing is sent without a name, and nobody knows whether this is one.
    let tab = browser.open(
        "<form action=/sent><input name=user autocomplete=username><input name=q value=words><button name=go>Go</button></form>",
    );
    tab.click("user");
    tab.field();
    tab.click("go");
    tab.assert_gone();
    drop(tab);

    let tab = browser.open("<input name=user autocomplete=username value=me><input name=code>");
    tab.click("code");
    tab.press_enter();
    tab.click("user");
    tab.field();
    tab.press_enter();
    tab.assert_sent("me", "");
}

fn fields_need_no_form(browser: &Browser) {
    let tab = browser.open("<input name=user><form><input name=q></form><input name=pass type=password autocomplete=off><input name=code>");
    tab.click("user");
    let field = tab.field();
    assert!(tab.fill(&field, "me", "secret"));
    tab.expect(
        "field('user').value + field('q').value + field('pass').value",
        "mesecret",
    );
    // Enter in another field says nothing.
    tab.click("code");
    tab.press_enter();
    tab.click("pass");
    tab.field();
    tab.press_enter();
    tab.assert_sent("me", "secret");
}

fn a_sign_up_form_takes_a_new_password(browser: &Browser) {
    let tab = browser.open(
        "<form action=/sent><input name=user autocomplete=username value=me>
        <input name=first type=password autocomplete=new-password maxlength=30>
        <input name=second type=password autocomplete=new-password maxlength=20><button name=go>Go</button></form>",
    );
    for name in ["user", "first", "second"] {
        tab.click(name);
        let field = tab.field();
        assert_eq!(field.places, places(false, Some(20)));
        tab.run("log.length = 0");
        // A saved login doesn't belong here.
        assert!(tab.fill(&field, "other", "secret"));
        assert!(tab.fill_new(&field, name));
        tab.expect(
            "log",
            &["first", "second"]
                .map(|place| format!("input {place} {name} true,change {place} {name} true"))
                .join(","),
        );
        assert_eq!(tab.run("document.activeElement.name"), name);
    }
    assert_eq!(tab.run("field('user').value"), "me");
    tab.click("go");
    tab.assert_sent("me", "second");
    tab.assert_gone();

    drop(tab);

    // Nobody can write in these.
    let tab = browser.open(
        "<form><input name=user><input name=pass type=password autocomplete=current-password>
        <input type=password autocomplete=new-password readonly>
        <input type=password autocomplete=new-password disabled></form>",
    );
    tab.click("pass");
    assert_eq!(tab.field().places, places(true, None));
}

const CHANGE: &str = "<form action=/sent><input name=old type=password>
    <input name=first type=password><input name=second type=password><button name=go>Go</button></form>";

fn the_old_password_stays_when_there_is_a_new_one(browser: &Browser) {
    let tab = browser.open(CHANGE);
    tab.click("first");
    let field = tab.field();
    assert_eq!(field.places, places(true, Some(u32::MAX)));
    assert!(tab.fill(&field, "", "saved"));
    assert!(tab.fill_new(&field, "new"));
    let values = "[field('old').value, field('first').value, field('second').value]";
    tab.expect(values, "saved,new,new");
    tab.click("go");
    tab.assert_sent("", "new");
}

fn a_new_password_only_goes_where_nobody_can_read_it(browser: &Browser) {
    for name in ["old", "first", "second"] {
        let tab = browser.open(&format!("{CHANGE}{LAST}"));
        tab.click("first");
        let field = tab.field();
        tab.run(&format!("field('{name}').type = 'text'"));
        assert!(tab.fill_new(&field, "made up"));
        tab.finish();
        // The one that is left mustn't get it either, if it's for the old password.
        assert_eq!(tab.run("field('old').value"), "", "{name}");
        assert_eq!(tab.run(&format!("field('{name}').value")), "");
    }
}

fn a_page_can_change_while_it_gets_a_new_password(browser: &Browser) {
    for (change, expected) in [
        ("field('second').type = 'text'", ",made up,"),
        ("field('second').readOnly = true", ",made up,"),
        ("field('first').type = 'text'", ",made up,"),
        // Many pages are drawn again after each change.
        (
            "field('second').replaceWith(field('second').cloneNode())",
            ",made up,made up",
        ),
    ] {
        let tab = browser.open(&format!(
            "{CHANGE}{LAST}<script>field('first').oninput = () => {{ {change} }}</script>"
        ));
        tab.click("first");
        let field = tab.field();
        assert!(tab.fill_new(&field, "made up"));
        tab.finish();
        let values = "[field('old').value, field('first').value, field('second').value]";
        assert_eq!(tab.run(values), expected, "{change}");
    }
}

fn a_password_only_goes_where_nobody_can_read_it(browser: &Browser) {
    for name in ["user", "pass"] {
        let tab = browser.open(&format!("{LOGIN}{LAST}"));
        tab.run("field('user').setAttribute('autocomplete', 'username')");
        tab.click(name);
        let field = tab.field();
        tab.run("field('pass').type = 'text'");
        assert!(tab.fill(&field, "me", "secret"));
        tab.finish();
        assert_eq!(tab.run("field('user').value + field('pass').value"), "");
    }
}

fn only_fields_that_are_still_there_are_filled_in(browser: &Browser) {
    for change in [
        "field('pass').disabled = true",
        "field('pass').readOnly = true",
        "(old.remove(), '')",
        "field('pass').replaceWith(field('pass').cloneNode())",
    ] {
        let tab = browser.open(&format!("{LOGIN}{LAST}"));
        tab.run("(window.old = document.forms[0], '')");
        tab.click("pass");
        let field = tab.field();
        tab.run(change);
        assert!(tab.fill(&field, "me", "secret"));
        tab.finish();
        let values = tab.run("old.elements.user.value + old.elements.pass.value");
        assert_eq!(values, "", "{change}");
    }

    let tab = browser.open(LOGIN);
    tab.run("field('user').readOnly = true");
    tab.click("pass");
    let field = tab.field();
    assert!(tab.fill(&field, "me", "secret"));
    tab.expect("field('user').value + field('pass').value", "secret");
}

fn a_page_that_was_left_gets_nothing(browser: &Browser) {
    let tab = browser.open(LOGIN);
    tab.click("pass");
    let field = tab.field();
    tab.page.load(browser.address("127.0.0.1", LOGIN));
    tab.assert_gone();
    assert!(!tab.fill(&field, "me", "secret"));
    // The old page may count as loaded for another moment.
    tab.expect("typeof field + document.readyState", "functioncomplete");
    tab.click("pass");
    let new_field = tab.field();
    assert!(!tab.fill(&field, "me", "secret"));
    assert!(tab.fill(&new_field, "", "other"));
    tab.expect("field('user').value + field('pass').value", "other");
}

fn a_login_is_read_before_the_page_clears_it(browser: &Browser) {
    let tab = browser.open(&format!(
        "{LOGIN}<script>
        const form = document.forms[0];
        let sent = 0;
        form.onsubmit = event => {{
            event.preventDefault();
            sent++;
            form.reset();
        }};
        </script>"
    ));
    let write = |password: &str| {
        tab.run(&format!(
            "(field('user').value = 'me', field('pass').value = '{password}')"
        ));
    };
    tab.click("pass");
    tab.field();
    write("secret");
    tab.click("go");
    tab.assert_sent("me", "secret");
    tab.expect("sent + field('pass').value", "1");
    // The person tries again.
    write("better");
    tab.click("go");
    tab.assert_sent("me", "better");
    tab.expect("sent", "2");
    // Now the page sends the form in its own way, with a password that it has made.
    write("made of better");
    tab.run("form.submit()");
    tab.assert_gone();
}

fn scripts_can_send_a_form(browser: &Browser) {
    for send in ["submit", "requestSubmit"] {
        let tab = browser.open(&format!(
            "{LOGIN}<button name=own onclick=document.forms[0].{send}()>Own</button>"
        ));
        tab.click("pass");
        let field = tab.field();
        assert!(tab.fill(&field, "me", "secret"));
        tab.expect("field('pass').value", "secret");
        tab.click("own");
        tab.assert_sent("me", "secret");
        tab.assert_gone();
    }
    // There was no login yet when the person sent this one before.
    let tab = browser.open(&format!(
        "{LOGIN}<button name=own onclick=document.forms[0].submit()>Own</button>
        <script>let sent = 0; document.forms[0].onsubmit = () => !++sent</script>"
    ));
    tab.click("go");
    tab.expect("sent", "1");
    tab.run("field('pass').value = 'secret'");
    tab.click("own");
    tab.assert_sent("", "secret");
}

fn a_form_with_mistakes_is_not_sent(browser: &Browser) {
    let tab = browser.open(LOGIN);
    tab.run("field('user').required = true");
    tab.run("field('pass').value = 'secret'");
    tab.click("go");
    // The page shows where the mistake is.
    tab.field();
    tab.run("field('user').value = 'me'");
    tab.click("go");
    tab.assert_sent("me", "secret");
}

fn a_frame_names_the_page_around_it(browser: &Browser) {
    // The page around the frame can't say where the field is.
    let content = format!(
        "{LOGIN}<style>[name=pass] {{ position: fixed; inset: 0; width: 100%; height: 100% }}</style>
        <script>onchange = () => parent.postMessage(field('pass').value, '*')</script>"
    );
    let frame = |host| browser.address(host, &content);
    let tab = browser.open(&format!(
        "<iframe name=frame src='{}'></iframe>
        <script>onmessage = ({{ data }}) => typeof data === 'string' && log.push(data)</script>",
        frame("127.0.0.1")
    ));
    tab.click_through("frame", "pass");
    let field = tab.field();
    let origins = [browser.origin("127.0.0.1"), browser.origin("127.0.0.1")];
    assert_eq!(field.origins, origins);
    assert!(tab.fill(&field, "me", "secret"));
    tab.expect("log", ",secret");
    tab.press_enter();
    let Said::Sent(from, name, password) = tab.said() else {
        panic!("nothing was sent");
    };
    assert_eq!(
        (&from[..], &*name, &*password),
        (&origins[..], "me", "secret")
    );
}

/// Otherwise it could take the place of the field, or of the login, that the person means.
fn a_frame_of_another_website_says_nothing(browser: &Browser) {
    let content = format!(
        "{LOGIN}<style>[name=pass] {{ position: fixed; inset: 0; width: 100%; height: 100% }}</style>
        <script>field('pass').value = 'other'; onsubmit = () => parent.postMessage('sent', '*')</script>"
    );
    let frame = browser.address("localhost", &content);
    let tab = browser.open(&format!(
        "{LOGIN}<iframe name=frame src='{frame}'></iframe>
        <script>onmessage = ({{ data }}) => typeof data === 'string' && log.push(data)</script>"
    ));
    tab.run("field('pass').value = 'secret'");
    tab.click_through("frame", "pass");
    tab.wait_for_keys("localhost pass");
    tab.press_enter();
    tab.expect("log", "sent");
    tab.click("pass");
    assert_eq!(tab.field().origins, [browser.origin("127.0.0.1")]);
    tab.wait_for_keys("127.0.0.1 pass");
    tab.press_enter();
    tab.assert_sent("", "secret");
}

fn other_fields_say_nothing(browser: &Browser) {
    let tab = browser.open(&format!(
        "<form><input name=q type=search></form><form><input name=mail type=email autocomplete=email></form>
        <form><input name=code type=password autocomplete=one-time-code></form><input name=alone>{LOGIN}"
    ));
    let click = |name| {
        tab.click(name);
        tab.expect("document.activeElement.name", name);
    };
    ["q", "mail", "code", "alone"].into_iter().for_each(click);
    // Scripts can't make up a focus.
    tab.run("field('pass').dispatchEvent(new FocusEvent('focus'))");
    click("pass");
    tab.field();
    tab.page.load(browser.address("127.0.0.1", ""));
    tab.assert_gone();
}

fn a_click_in_a_field_with_the_focus_says_so_again(browser: &Browser) {
    let tab = browser.open(&format!("{LOGIN}<script>field('pass').focus()</script>"));
    tab.field();
    tab.click("pass");
    tab.field();
}

fn a_page_can_change_while_it_is_filled_in(browser: &Browser) {
    let tab = browser.open(&format!(
        "{LOGIN}{LAST}<script>field('user').oninput = () => field('pass').type = 'text'</script>"
    ));
    tab.click("pass");
    let field = tab.field();
    assert!(tab.fill(&field, "me", "secret"));
    tab.expect("field('user').value", "me");
    tab.finish();
    assert_eq!(tab.run("field('pass').value"), "");
}

/// Answers with the page that the address itself holds.
fn serve() -> u16 {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    thread::spawn(move || {
        for connection in server.incoming() {
            thread::spawn(move || answer(connection.unwrap()));
        }
    });
    port
}

fn answer(mut connection: TcpStream) {
    let mut head = BufReader::new(connection.try_clone().unwrap())
        .lines()
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty());
    // Browsers may open a connection and not use it.
    let Some(request) = head.next() else {
        return;
    };
    head.for_each(drop);
    let path = request.split(' ').nth(1).unwrap();
    let address = Url::parse("http://any").unwrap().join(path).unwrap();
    let mut parts = address.query_pairs();
    let page = parts.find(|(name, _)| name == "page");
    let page = page.map(|(_, page)| page).unwrap_or_default();
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

fn main() -> ExitCode {
    let mut arguments = std::env::args().skip(1);
    let first = arguments.next();
    if first.as_deref() == Some("--content-process") {
        servo::run_content_process(arguments.next().unwrap());
        return ExitCode::SUCCESS;
    }
    if !cfg!(target_os = "linux") {
        println!("Nobody has tried these tests on this system yet");
        return ExitCode::SUCCESS;
    }
    let part = first
        .filter(|first| !first.starts_with('-'))
        .unwrap_or_default();
    let browser = Browser::start();
    let mut has_failed = false;
    for (name, test) in TESTS.iter().filter(|(name, _)| name.contains(&part)) {
        let is_ok = catch_unwind(AssertUnwindSafe(|| test(&browser))).is_ok();
        println!("test {name} ... {}", if is_ok { "ok" } else { "FAILED" });
        has_failed |= !is_ok;
    }
    ExitCode::from(u8::from(has_failed))
}
