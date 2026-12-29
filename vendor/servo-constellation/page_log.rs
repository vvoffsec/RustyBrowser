/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Puts what page processes print, such as the reason of a crash, in the browser's own log. A page
//! process doesn't get the log or the terminal itself, because it could read or change what is
//! there.

use std::io::{BufRead, BufReader, Read, Write};
use std::{io, thread};

/// Longer lines are split, in bytes.
const LONGEST_LINE: u64 = 1000;

/// How much one process may print, in bytes. It mustn't fill up the disk.
const MOST_TEXT: usize = 10 << 20;

pub(crate) fn pass_on(from: impl Read + Send + 'static, process: u32) -> io::Result<()> {
    thread::Builder::new()
        .name("PageLog".into())
        .spawn(move || copy(from, io::stderr(), process))?;
    Ok(())
}

fn copy(from: impl Read, mut to: impl Write, process: u32) {
    let mut from = BufReader::new(from).take(0);
    let mut left = MOST_TEXT;
    let mut line = Vec::new();
    loop {
        line.clear();
        from.set_limit(LONGEST_LINE);
        match from.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        // Keep reading, because the process would wait otherwise.
        if left == 0 {
            continue;
        }
        left = left.saturating_sub(line.len());
        // The log can be gone, which is no reason to stop.
        let _ = writeln!(to, "[page {process}] {}", printable(&line));
        if left == 0 {
            let _ = writeln!(
                to,
                "[page {process}] printed too much, the rest is left out"
            );
        }
    }
}

/// Without characters that control the terminal or change the order of the text.
fn printable(line: &[u8]) -> String {
    let mut text = String::new();
    for c in String::from_utf8_lossy(line).trim_end().chars() {
        match c {
            '\t' => text.push(c),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => text.extend(c.escape_unicode()),
            _ if c.is_control() => text.extend(c.escape_unicode()),
            _ => text.push(c),
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_of(printed: &[u8]) -> String {
        let mut log = Vec::new();
        copy(printed, &mut log, 7);
        String::from_utf8(log).unwrap()
    }

    #[test]
    fn a_page_cannot_control_the_terminal_or_print_as_the_browser() {
        let log = log_of(b"\x1b[2J\x07thread panicked:\r\n\tat 1\xff\nA page crashed\xe2\x80\xae");
        assert_eq!(
            log,
            "[page 7] \\u{1b}[2J\\u{7}thread panicked:\n\
             [page 7] \tat 1\u{fffd}\n\
             [page 7] A page crashed\\u{202e}\n"
        );
    }

    #[test]
    fn a_page_cannot_fill_the_disk() {
        // The end of the line never comes.
        let log = log_of(&vec![b'a'; 3 * MOST_TEXT]);
        assert!(log.len() < MOST_TEXT + MOST_TEXT / 20);
        assert!(log.lines().all(|line| line.len() < 1100));
        assert!(log.ends_with("printed too much, the rest is left out\n"));
    }
}
