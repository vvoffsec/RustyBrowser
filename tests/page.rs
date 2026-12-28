//! Opens a real page in the browser and lets the page report what works.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// Uses fonts, compiled JavaScript and time zones, then reports to the server it came from.
const PAGE: &str = r#"<!DOCTYPE html>
<span id="narrow">iiiiiiiiii</span><br><span id="wide">WWWWWWWWWW</span>
<script>
const width = id => document.getElementById(id).getBoundingClientRect().width;
let sum = 0;
for (let i = 0; i < 3e6; i++) sum = (sum + i * 7) % 1000003;
const report = new URLSearchParams({
    fonts: width("narrow") > 0 && width("wide") > 2 * width("narrow"),
    script: sum === EXPECTED_SUM,
    time_zone: new Date().toLocaleString("en", { timeZone: "Asia/Tokyo" }) !==
        new Date().toLocaleString("en", { timeZone: "America/New_York" }),
});
fetch("/report/" + location.hostname + "?" + report);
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
            .arg(format!("http://127.0.0.1:{port}/"))
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, &temporary)))
            .spawn()
            .unwrap(),
    );
    let results = wait_for_reports(&reports);
    let cache_on_disk = temporary.join("cache.sqlite3").exists();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    let good = "fonts=true&script=true&time_zone=true";
    // The frame is from another site, so it runs in a process of its own.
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
    // Read the headers too: closing with unread data would cut the answer off.
    while lines
        .next()
        .is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
    {}

    let path = request.split(' ').nth(1).unwrap_or_default();
    let mut body = String::new();
    if path == "/" || path == "/frame" {
        let sum = (0..3_000_000u64).fold(0, |sum, i| (sum + i * 7) % 1_000_003);
        body = PAGE.replace("EXPECTED_SUM", &sum.to_string());
    }
    if path == "/" {
        body += &format!("<iframe src=\"http://localhost:{port}/frame\"></iframe>");
    }
    if let Some((site, report)) = path
        .strip_prefix("/report/")
        .and_then(|p| p.split_once('?'))
    {
        let _ = reports.send((site.to_owned(), report.to_owned()));
    }
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}
