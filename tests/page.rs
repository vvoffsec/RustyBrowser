//! Opens a real page in the browser and lets the page report what works.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// Uses fonts, compiled JavaScript, time zones, cookies, storage and an image from another site,
/// then reports to the server it came from.
const PAGE: &str = r#"<!DOCTYPE html>
<span id="narrow">iiiiiiiiii</span><br><span id="wide">WWWWWWWWWW</span>
<script>
const width = id => document.getElementById(id).getBoundingClientRect().width;
let sum = 0;
for (let i = 0; i < 3e6; i++) sum = (sum + i * 7) % 1000003;
document.cookie = "name=value";
localStorage.setItem("name", "value");
const image = new Image();
const loaded = new Promise(done => image.onload = image.onerror = done);
image.src = "http://OTHER_SITE/image.svg";
loaded.then(() => fetch("/report/" + location.hostname + "?" + new URLSearchParams({
    fonts: width("narrow") > 0 && width("wide") > 2 * width("narrow"),
    script: sum === EXPECTED_SUM,
    time_zone: new Date().toLocaleString("en", { timeZone: "Asia/Tokyo" }) !==
        new Date().toLocaleString("en", { timeZone: "America/New_York" }),
    cookies: document.cookie === "name=value",
    storage: localStorage.getItem("name") === "value",
    image: image.naturalWidth === 7,
})));
</script>
"#;

struct Browser(Child);

impl Drop for Browser {
    fn drop(&mut self) {
        // Content processes notice that the browser is gone, and end too.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "opens a browser window"]
fn pages_and_frames_from_other_sites_work() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, reports) = channel();
    std::thread::spawn(move || {
        for connection in server.incoming() {
            let sender = sender.clone();
            std::thread::spawn(move || answer(connection.unwrap(), port, &sender));
        }
    });

    let temporary = std::env::temp_dir().join(format!("rustybrowser-{}", std::process::id()));
    std::fs::create_dir(&temporary).unwrap();
    let browser = Browser(
        Command::new(env!("CARGO_BIN_EXE_rustybrowser"))
            // Sends the browser on to 127.0.0.1, which needs a process of its own.
            .arg(format!("http://localhost:{port}/moved"))
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, &temporary)))
            .spawn()
            .unwrap(),
    );
    let results = wait_for_reports(&reports);
    let cache_on_disk = temporary.join("cache.sqlite3").exists();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    let good = "fonts=true&script=true&time_zone=true&cookies=true&storage=true&image=true";
    // The frame is sent on to another site too. Each process can only use the cookies of the site
    // that it was started for, so these only work if both moved to a new one.
    let expected = ["127.0.0.1", "localhost"].map(|site| (site.to_owned(), good.to_owned()));
    assert_eq!(results, BTreeMap::from(expected));
    assert!(!cache_on_disk, "the web cache was written to disk");
}

fn wait_for_reports(reports: &Receiver<(String, String)>) -> BTreeMap<String, String> {
    let mut results = BTreeMap::new();
    while results.len() < 2 {
        match reports.recv_timeout(Duration::from_secs(120)) {
            Ok((site, report)) => results.insert(site, report),
            Err(_) => break,
        };
    }
    results
}

fn answer(mut connection: TcpStream, port: u16, reports: &Sender<(String, String)>) {
    let mut lines = BufReader::new(connection.try_clone().unwrap()).lines();
    // Browsers may open a connection and not use it.
    let Some(Ok(request)) = lines.next() else {
        return;
    };
    // Read all headers: closing with unread data would cut the answer off.
    let headers: String = lines
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .map(|line| line.to_lowercase() + "\n")
        .collect();

    let path = request.split(' ').nth(1).unwrap_or_default();
    let other_site = if headers.contains("host: localhost") {
        format!("127.0.0.1:{port}")
    } else {
        format!("localhost:{port}")
    };
    if let Some(name) = path.strip_prefix("/moved") {
        let _ = write!(
            connection,
            "HTTP/1.1 302 Found\r\nLocation: http://{other_site}/{name}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }

    let mut body = String::new();
    let mut content_type = "text/html";
    if path == "/image.svg" {
        content_type = "image/svg+xml";
        body = r#"<svg xmlns="http://www.w3.org/2000/svg" width="7" height="7"/>"#.to_owned();
    }
    if path == "/" || path == "/frame" {
        let sum = (0..3_000_000u64).fold(0, |sum, i| (sum + i * 7) % 1_000_003);
        body = PAGE
            .replace("EXPECTED_SUM", &sum.to_string())
            .replace("OTHER_SITE", &other_site);
    }
    if path == "/" {
        body += "<iframe src=\"/movedframe\"></iframe>";
    }
    if let Some((site, report)) = path
        .strip_prefix("/report/")
        .and_then(|p| p.split_once('?'))
    {
        let _ = reports.send((site.to_owned(), report.to_owned()));
    }
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}
