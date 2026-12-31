//! Shows with the real browser and the real vault that a login can be saved, made up and filled in
//! later. The vault has to be built as `programs` says:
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
use std::time::Duration;

use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};

use programs::{Browser, Computer, LONG, Person, has, repeat_until};

const USERNAME: &str = "somebody";
const SECRET: &str = "madeuponlyfortests";
const NEW_USERNAME: &str = "newcomer";
const USERNAME_ALONE: &str = "separate";

/// Says when the person is in one of the fields, and when the password has been written.
const PAGE: &str = r#"<!DOCTYPE html><style>* { margin: 0 } input, button {
    position: absolute; left: 0; width: 300px; height: 90px }</style>
<form method="post" action="/sent"><input name="username" autocomplete="username"
    onfocus="fetch('/focused')"><input name="password" type="password" style="top: 100px"
    onfocus="fetch('/password-focused')" oninput="LONG_ENOUGH"><button
    style="top: 200px">Sign in</button></form>"#;

/// Not once for each letter that is typed.
const LONG_ENOUGH: &str = "if (this.value.length >= SECRET) fetch('/filled')";
/// The second field that a page to sign up has.
const REPEATED: &str = r#"<input name="repeated" type="password" style="top: 300px"
    autocomplete="new-password">"#;

// Where all of that is on the screen. There is no window manager, so the window is in its corner. The
// bar is 84 high, and the window 800 wide.
const NAME: (i16, i16) = (100, 84 + 45);
const PASSWORD: (i16, i16) = (100, 84 + 145);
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
    let mut body = String::new();
    (reader.take(length.unwrap_or(0)))
        .read_to_string(&mut body)
        .unwrap();
    let said = if path == "/sent" { &body } else { path };
    if path != "/favicon.ico" {
        let _ = seen.send(said.to_owned());
    }
    let long_enough = LONG_ENOUGH.replace("SECRET", &SECRET.len().to_string());
    let page = PAGE.replace("LONG_ENOUGH", &long_enough);
    let without = |name: &str| {
        let (before, field) = page.split_once(&format!("<input name=\"{name}\"")).unwrap();
        // The handlers have a sign like that too.
        let (_, after) = field.split_once("\">").unwrap();
        format!("{before}{after}")
    };
    let page = match path {
        "/new" => page
            .replace(
                "type=\"password\"",
                "type=\"password\" autocomplete=\"new-password\"",
            )
            .replace("<button", &format!("{REPEATED}<button")),
        // The user name and the password on two pages.
        "/name" => without("password").replace("/sent", "/password"),
        "/password" => without("username"),
        _ => page,
    };
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

impl Person {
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

/// The browser and the person at a page with a login.
struct Visit {
    browser: Browser,
    person: Person,
}

/// What the pages say. Some things are said several times.
struct Site {
    port: u16,
    seen: Receiver<String>,
}

impl Site {
    fn wait_for(&self, wanted: &str) -> String {
        let mut all =
            std::iter::repeat_with(|| self.seen.recv_timeout(LONG).expect("no page works"));
        all.find(|said| said.starts_with(wanted)).unwrap()
    }

    /// Does this until the page says something.
    fn repeat_until(&self, wanted: &str, act: impl Fn(Duration)) {
        repeat_until(|pause| {
            act(pause);
            self.seen
                .recv_timeout(pause)
                .ok()
                .filter(|said| said == wanted)
        });
    }

    /// The person is in the field for the user name then.
    fn visit(&self, computer: &Computer, path: &str) -> Visit {
        let browser = Browser::open(computer, &format!("http://localhost:{}{path}", self.port));
        self.wait_for(path);
        let person = Person::at(&browser);
        self.focus(&person);
        Visit { browser, person }
    }

    fn focus(&self, person: &Person) {
        // A click does nothing before the page is drawn.
        self.repeat_until("/focused", |_| person.click(NAME));
    }

    /// Fills in the first login and sends it. Returns what was sent.
    fn sign_in_with_the_vault(&self, person: &Person) -> String {
        self.repeat_until("/filled", |pause| {
            person.click(LOGIN_BUTTON);
            thread::sleep(pause);
            person.click(FIRST_LOGIN);
        });
        person.click(SIGN_IN);
        self.wait_for("username=")
    }

    fn sign_in_by_hand(&self, person: &Person, username: &str) {
        person.write(&format!("{username}\t{SECRET}"));
        self.wait_for("/filled");
        person.click(SIGN_IN);
        assert_eq!(
            self.wait_for("username="),
            format!("username={username}&password={SECRET}")
        );
    }
}

#[test]
#[ignore = "opens a browser window"]
fn logins_are_saved_made_up_and_filled_in() {
    let computer = Computer::new();
    let (port, seen) = serve();
    let site = Site { port, seen };
    let vault = computer.vault_folder.join("vault");
    // Presses the button until the vault has written something.
    let save = |person: &Person| {
        let before = fs::read(&vault).unwrap();
        repeat_until(|pause| {
            // Without the button, this is the end of the address.
            person.click(LOGIN_BUTTON);
            thread::sleep(pause);
            (fs::read(&vault).unwrap() != before).then_some(())
        });
    };
    let mut logs = vec![];

    let Visit { browser, person } = site.visit(&computer, "/open");
    site.sign_in_by_hand(&person, USERNAME);
    save(&person);
    logs.push(browser.close());

    let Visit { browser, person } = site.visit(&computer, "/open");
    let login = format!("username={USERNAME}&password={SECRET}");
    assert_eq!(site.sign_in_with_the_vault(&person), login);
    logs.push(browser.close());

    // The newest login comes first in the list, and has the user name without another click.
    let Visit { browser, person } = site.visit(&computer, "/new");
    person.write(NEW_USERNAME);
    let before = fs::read(&vault).unwrap();
    site.repeat_until("/filled", |_| {
        // The vault makes up another one each time, also while the page is still getting this one.
        if fs::read(&vault).unwrap() == before {
            person.click(LOGIN_BUTTON);
        }
    });
    let with_password = fs::read(&vault).unwrap();
    assert!(with_password != before, "nobody would know the password");
    person.click(SIGN_IN);
    let sent = site.wait_for("username=");
    let (login, repeated) = sent.rsplit_once("&repeated=").unwrap();
    let (username, password) = login.split_once("&password=").unwrap();
    // As the vault made it up. Forms send some characters in another way.
    let secret = password.replace("%3A", ":").replace("%21", "!");
    assert_eq!(secret.len(), 20);
    assert_eq!(username, format!("username={NEW_USERNAME}"));
    assert_eq!(password, repeated);
    repeat_until(|pause| {
        thread::sleep(pause);
        (fs::read(&vault).unwrap() != with_password).then_some(())
    });
    logs.push(browser.close());

    let Visit { browser, person } = site.visit(&computer, "/open");
    assert_eq!(site.sign_in_with_the_vault(&person), login);

    let never = computer.vault_folder.join("test-never");
    fs::write(&never, "").unwrap();
    site.focus(&person);
    site.sign_in_by_hand(&person, "unwanted");
    save(&person);
    // The vault would say yes to everything now.
    fs::remove_file(never).unwrap();
    let before = fs::read(&vault).unwrap();
    site.focus(&person);
    site.sign_in_by_hand(&person, "unwanted");
    for _ in 0..5 {
        thread::sleep(Duration::from_millis(300));
        person.click(LOGIN_BUTTON);
    }
    logs.push(browser.close());
    assert!(fs::read(&vault).unwrap() == before, "it was saved");

    // The password is on the page after the user name, and they are saved together.
    let Visit { browser, person } = site.visit(&computer, "/name");
    person.write(USERNAME_ALONE);
    person.click(SIGN_IN);
    site.wait_for("/password");
    site.repeat_until("/password-focused", |_| person.click(PASSWORD));
    person.write(SECRET);
    site.wait_for("/filled");
    person.click(SIGN_IN);
    assert_eq!(site.wait_for("password="), format!("password={SECRET}"));
    save(&person);
    site.focus(&person);
    let login = format!("username={USERNAME_ALONE}&password={SECRET}");
    assert_eq!(site.sign_in_with_the_vault(&person), login);
    logs.push(browser.close());

    for log in logs {
        for secret in [
            SECRET,
            USERNAME,
            NEW_USERNAME,
            USERNAME_ALONE,
            "unwanted",
            &secret,
            password,
        ] {
            assert!(!has(&log, secret), "{secret} is in the log");
        }
    }
    for secret in [SECRET, &secret, password] {
        assert_eq!(computer.files_with(secret), <[PathBuf; 0]>::default());
    }
    let _ = fs::remove_dir_all(&computer.folder);
}
