//! Shows with the real browser and the real vault that a login can be saved and filled in later. The
//! vault has to be built as `programs` says:
//!
//!     cargo test --test logins -- --ignored

// Only there can a test press buttons without disturbing anybody.
#![cfg(target_os = "linux")]

mod programs;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, InputFocus, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;

use programs::{Browser, Computer, LONG, has, window_of};

const USERNAME: &str = "somebody";
const SECRET: &str = "madeuponlyfortests";

/// Says when the person is in the field for the user name, and when it has a password.
const PAGE: &str = r#"<!DOCTYPE html><style>* { margin: 0 } input, button {
    position: absolute; left: 0; width: 300px; height: 90px }</style>
<form method="post" action="/sent"><input name="username"><input name="password" type="password"
    style="top: 100px"><button style="top: 200px">Sign in</button></form><script>
document.querySelector("[type=password]").oninput = event => {
    // Not once for each letter that is typed.
    if (event.target.value.length === SECRET) fetch("/filled");
};
document.querySelector("[name=username]").onfocus = () => fetch("/focused");
</script>"#;

// Where all of that is on the screen. There is no window manager, so the window is in its corner. The
// bar is 84 high, and the window 800 wide.
const NAME: (i16, i16) = (100, 84 + 45);
const SIGN_IN: (i16, i16) = (100, 84 + 245);
/// Whichever button for logins is there, if it's the only one.
const LOGIN_BUTTON: (i16, i16) = (714, 61);
/// Below the heading of the list.
const FIRST_LOGIN: (i16, i16) = (714, 84 + 6 + 30 + 15);

/// Tells the path of each request, or what was sent.
fn serve() -> (u16, Receiver<String>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, seen) = channel();
    thread::spawn(move || {
        for connection in server.incoming() {
            let sender = sender.clone();
            thread::spawn(move || answer(connection.unwrap(), &sender));
        }
    });
    (port, seen)
}

fn answer(mut connection: TcpStream, seen: &Sender<String>) {
    let mut reader = BufReader::new(connection.try_clone().unwrap());
    let head: Vec<_> = (reader.by_ref().lines())
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    // Browsers may open a connection and not use it.
    let Some(path) = head.first().and_then(|line| line.split(' ').nth(1)) else {
        return;
    };
    let length = head.iter().find_map(|line| {
        let (name, value) = line.split_once(": ")?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.parse().unwrap())
    });
    let mut said = path.to_owned();
    if path == "/sent" {
        said.clear();
        let body = reader.take(length.unwrap_or(0));
        { body }.read_to_string(&mut said).unwrap();
    }
    if path != "/favicon.ico" {
        let _ = seen.send(said);
    }
    let page = if path == "/open" {
        PAGE.replace("SECRET", &SECRET.len().to_string())
    } else {
        "<!DOCTYPE html>Welcome".into()
    };
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

/// Moves the mouse and presses keys.
struct Person {
    display: x11rb::rust_connection::RustConnection,
    root: u32,
}

impl Person {
    /// The browser gets the keyboard.
    fn at(browser: &Browser) -> Self {
        let (display, screen) = x11rb::connect(None).unwrap();
        let root = display.setup().roots[screen].root;
        let window = window_of(&display, root, browser.process.id()).expect("there is no window");
        let focus = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
        focus.unwrap().check().unwrap();
        Self { display, root }
    }

    fn does(&self, event: u8, detail: u8, (x, y): (i16, i16)) {
        let input = (self.display).xtest_fake_input(event, detail, 0, self.root, x, y, 0);
        input.unwrap().check().unwrap();
        thread::sleep(Duration::from_millis(20));
    }

    fn click(&self, place: (i16, i16)) {
        self.does(MOTION_NOTIFY_EVENT, 0, place);
        self.does(BUTTON_PRESS_EVENT, 1, place);
        self.does(BUTTON_RELEASE_EVENT, 1, place);
    }

    /// Small letters and the Tab key on an English keyboard.
    fn write(&self, text: &str) {
        const ROWS: [(u8, &str); 3] = [(23, "\tqwertyuiop"), (38, "asdfghjkl"), (52, "zxcvbnm")];
        for letter in text.chars() {
            let key = ROWS.iter().find_map(|(first, row)| {
                let place = row.find(letter)?;
                Some(first + u8::try_from(place).unwrap())
            });
            for event in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
                self.does(event, key.unwrap(), (0, 0));
            }
        }
    }
}

/// Tries again and again, and waits longer each time, because a slow computer needs longer.
fn repeat_until<T>(mut act: impl FnMut(Duration) -> Option<T>) -> T {
    let (start, mut pause) = (Instant::now(), Duration::from_millis(500));
    loop {
        if let Some(done) = act(pause) {
            return done;
        }
        assert!(start.elapsed() < LONG, "nothing came of it");
        pause = pause * 3 / 2;
    }
}

#[test]
#[ignore = "opens a browser window"]
fn a_login_is_saved_and_filled_in() {
    let computer = Computer::new();
    let (port, seen) = serve();
    // Some things are said several times.
    let wait_for = |wanted: &str| {
        let mut all = std::iter::repeat_with(|| seen.recv_timeout(LONG).expect("no page works"));
        all.find(|said| said.starts_with(wanted)).unwrap()
    };
    let open = || {
        let browser = Browser::open(&computer, &format!("http://localhost:{port}/open"));
        wait_for("/open");
        let person = Person::at(&browser);
        // A click does nothing before the page is drawn.
        repeat_until(|pause| {
            person.click(NAME);
            seen.recv_timeout(pause)
                .ok()
                .filter(|said| said == "/focused")
        });
        (browser, person)
    };
    let login = format!("username={USERNAME}&password={SECRET}");

    let (browser, person) = open();
    person.write(&format!("{USERNAME}\t{SECRET}"));
    wait_for("/filled");
    person.click(SIGN_IN);
    assert_eq!(wait_for("username="), login);
    let vault = computer.vault_folder.join("vault");
    let before = fs::read(&vault).unwrap();
    repeat_until(|pause| {
        // Without the button, this is the end of the address.
        person.click(LOGIN_BUTTON);
        thread::sleep(pause);
        (fs::read(&vault).unwrap() != before).then_some(())
    });
    let first_log = browser.close();

    let (browser, person) = open();
    repeat_until(|pause| {
        person.click(LOGIN_BUTTON);
        thread::sleep(pause);
        person.click(FIRST_LOGIN);
        seen.recv_timeout(pause)
            .ok()
            .filter(|said| said == "/filled")
    });
    person.click(SIGN_IN);
    assert_eq!(wait_for("username="), login);
    let second_log = browser.close();

    for log in [first_log, second_log] {
        assert!(
            !has(&log, SECRET) && !has(&log, USERNAME),
            "it's in the log"
        );
    }
    assert_eq!(computer.files_with(SECRET), <[PathBuf; 0]>::default());
    let _ = fs::remove_dir_all(&computer.folder);
}
