//! Shows with the real browser and the real vault that people stay signed in. The vault has to be
//! built with a feature that answers its questions:
//!
//!     cargo build --manifest-path vault/Cargo.toml --target-dir vault/target --features test-prompts
//!     cargo test --test sign_ins -- --ignored

mod programs;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use programs::{Browser, Computer, LONG, PASSWORD, has};

/// What the website knows the person by.
const COOKIE: &str = "made-up-cookie-7f3a";

/// Asks for something with the cookies that the browser has after this page.
const PAGE: &str = "<!DOCTYPE html><script>fetch('/after')</script>";

/// Leads to the website by itself.
const LEADS: &str =
    "<!DOCTYPE html><script>location = `http://localhost:${location.port}/`</script>";

/// The upper part fills the screen, and the rest leads to the website.
#[cfg(target_os = "linux")]
const LARGE: &str = r#"<!DOCTYPE html><html style="height: 100%"><script>
onclick = ({ clientY }) => {
    if (clientY < 200) document.documentElement.requestFullscreen();
    else location = `http://localhost:${location.port}/nothing`;
};
document.onfullscreenchange = () => fetch(document.fullscreenElement ? "/large" : "/small");
</script>"#;

fn saved(computer: &Computer) -> Vec<u8> {
    fs::read(computer.vault_folder.join("sign-ins")).unwrap_or_default()
}

/// Waits until the browser has saved something by itself.
fn wait_until_saved(computer: &Computer, before: &[u8]) {
    let start = Instant::now();
    while before == saved(computer) {
        assert!(start.elapsed() < LONG, "nothing was saved");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Closes the browser right after the last page. What has changed since `before` has to be saved
/// nevertheless.
fn close(browser: Browser, computer: &Computer, before: Option<&[u8]>) {
    // It isn't closed like by a person there.
    if cfg!(target_os = "macos")
        && let Some(before) = before
    {
        wait_until_saved(computer, before);
    }
    assert!(!has(&browser.close(), COOKIE), "the cookie is in the log");
}

/// The path of a request, and whether it has the cookie.
type Seen = (String, bool);

/// `/sign_in`, `/sign_out`, `/lead` and `/nothing` do what they say. Most others only show a page.
fn serve() -> (u16, Receiver<Seen>) {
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

fn answer(mut connection: std::net::TcpStream, seen: &Sender<Seen>) {
    let reader = BufReader::new(connection.try_clone().unwrap());
    let head: Vec<_> = reader
        .lines()
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    // Browsers may open a connection and not use it.
    let Some(path) = head.first().and_then(|line| line.split(' ').nth(1)) else {
        return;
    };
    // The browser also asks for a picture for each page, at some moment.
    if path != "/favicon.ico" {
        let _ = seen.send((path.into(), has(head.join("\n").as_bytes(), COOKIE)));
    }
    let cookie = match path {
        "/sign_in" => format!("Set-Cookie: id={COOKIE}; HttpOnly; Max-Age=100000\r\n"),
        "/sign_out" => "Set-Cookie: id=; HttpOnly; Max-Age=0\r\n".into(),
        _ => String::new(),
    };
    let page = match path {
        "/lead" => LEADS,
        #[cfg(target_os = "linux")]
        "/open" => LARGE,
        _ => PAGE,
    };
    let status = if path == "/nothing" {
        "204 No Content"
    } else {
        "200 OK"
    };
    let _ = write!(
        connection,
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\n{cookie}Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

#[test]
#[ignore = "opens a browser window"]
fn people_stay_signed_in() {
    let computer = Computer::new();
    let (port, seen) = serve();
    let open = |path: &str| Browser::open(&computer, &format!("http://localhost:{port}{path}"));
    // Whether the page itself had the cookie, and what came after it.
    let next_two = || {
        let first = seen.recv_timeout(LONG).expect("no page was opened");
        let second = seen.recv_timeout(LONG).expect("the page didn't work");
        assert_eq!(second.0, "/after");
        [first.1, second.1]
    };

    // The first sign-in ever. The vault asks for the password because of it, but not at once.
    let before = saved(&computer);
    let browser = open("/sign_in");
    assert_eq!(next_two(), [false, true]);
    wait_until_saved(&computer, &before);
    assert_eq!(computer.files_with(COOKIE), <[PathBuf; 0]>::default());
    close(browser, &computer, None);
    let signed_in = saved(&computer);

    // They say no, and later they don't.
    computer.person_knows("something else");
    let browser = open("/");
    assert_eq!(next_two(), [false, false]);
    close(browser, &computer, None);
    assert!(signed_in == saved(&computer), "a no changed something");
    computer.person_knows(PASSWORD);
    // They would say yes now, but nobody asks because of a page that another one leads to.
    let browser = Browser::open(&computer, &format!("http://127.0.0.1:{port}/lead"));
    assert_eq!(seen.recv_timeout(LONG).unwrap(), ("/lead".into(), false));
    assert_eq!(next_two(), [false, false]);
    close(browser, &computer, None);
    let browser = open("/");
    assert_eq!(next_two(), [true, true]);
    close(browser, &computer, None);

    // The vault asks while a page fills the screen. The page could look like the vault afterwards.
    #[cfg(target_os = "linux")]
    {
        let browser = Browser::open(&computer, &format!("http://127.0.0.1:{port}/open"));
        assert_eq!(seen.recv_timeout(LONG).unwrap().0, "/open");
        let person = programs::Person::at(&browser);
        programs::repeat_until(|pause| {
            person.click((100, 184));
            seen.recv_timeout(pause)
                .ok()
                .filter(|said| said.0 == "/large")
        });
        person.click((100, 400));
        let mut next = [(); 2].map(|()| seen.recv_timeout(LONG).unwrap());
        next.sort();
        assert_eq!(next, [("/nothing".into(), true), ("/small".into(), false)]);
        close(browser, &computer, None);
    }

    let before = saved(&computer);
    let browser = open("/sign_out");
    assert_eq!(next_two(), [true, false]);
    close(browser, &computer, Some(&before));
    let browser = open("/");
    assert_eq!(next_two(), [false, false]);
    close(browser, &computer, None);

    assert_eq!(computer.files_with(COOKIE), <[PathBuf; 0]>::default());
    // On Windows, a program that has just ended can't always be removed yet.
    let _ = fs::remove_dir_all(&computer.folder);
}
