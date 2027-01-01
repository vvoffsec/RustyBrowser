//! Shows with the real browser that nobody loses a file by closing it. Needs the vault, see
//! `sign_ins.rs`.

#![cfg(unix)]

#[allow(dead_code, reason = "the other tests need the rest")]
mod programs;

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};
use std::thread;
use std::time::{Duration, Instant};

use programs::{Browser, Computer, LONG};

/// How the file starts. The rest never comes.
const START: &str = "the start of a file";

/// A website with nothing but this file, or an empty page at `/page`. Says when something was sent.
fn serve() -> (u16, Receiver<()>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, sent) = channel();
    thread::spawn(move || {
        let mut connections = Vec::new();
        for connection in server.incoming() {
            connections.extend(answer(connection.unwrap()));
            let _ = sender.send(());
        }
    });
    (port, sent)
}

/// Returns the connection if more should come.
fn answer(mut connection: TcpStream) -> Option<TcpStream> {
    let mut line = String::new();
    let reader = connection.try_clone().unwrap();
    BufReader::new(reader).read_line(&mut line).ok()?;
    let is_file = line.starts_with("GET /file ");
    let head = if is_file {
        "Content-Type: application/zip\r\nContent-Disposition: attachment\r\nContent-Length: 1000"
    } else {
        "Content-Type: text/html\r\nContent-Length: 0"
    };
    let body = if is_file { START } else { "" };
    write!(connection, "HTTP/1.1 200 OK\r\n{head}\r\n\r\n{body}").ok()?;
    is_file.then_some(connection)
}

#[test]
#[ignore = "opens a browser window"]
fn closing_asks_first_while_a_file_arrives() {
    let computer = Computer::new();
    let (port, sent) = serve();

    // With nothing to lose, it just ends.
    let browser = Browser::open(&computer, &format!("http://localhost:{port}/page"));
    sent.recv_timeout(LONG).expect("no page was opened");
    browser.ask_to_quit();
    browser.end();

    let mut browser = Browser::open(&computer, &format!("http://localhost:{port}/file"));
    let start = Instant::now();
    while computer.files_with(START).is_empty() {
        assert!(start.elapsed() < LONG, "no file arrives");
        thread::sleep(Duration::from_millis(50));
    }
    browser.ask_to_quit();
    thread::sleep(Duration::from_secs(3));
    let is_open = browser.process.try_wait().unwrap().is_none();
    assert!(is_open, "the file is lost without a question");
    // Who wants it twice means it.
    browser.ask_to_quit();
    browser.end();
    let _ = std::fs::remove_dir_all(&computer.folder);
}
