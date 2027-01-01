//! RustyBrowser: a security-focused desktop web browser built on Servo.

// Otherwise Windows opens a terminal beside the window. Those who build it want to see the log.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod asks;
mod bar;
mod blocking;
mod clipboard;
mod dangers;
mod default_browser;
mod door;
mod downloads;
mod drag;
mod folders;
mod frame;
mod import;
mod input;
mod keep;
#[allow(dead_code, unused_imports)]
#[path = "../vault/src/window/known_folders.rs"]
mod known_folders;
#[path = "../vault/src/window/less_motion.rs"]
mod less_motion;
mod lifetime;
mod logins;
mod memory;
mod notes;
mod over;
mod pace;
mod passkeys;
mod places;
mod policy;
mod position;
mod printing;
mod private;
#[cfg(target_os = "macos")]
mod quitting;
mod sandbox;
mod settings;
mod shown_text;
mod start;
mod tabs;
mod updates;
mod vault;
mod versions;

use std::error::Error;
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};

use winit::event_loop::EventLoop;

/// In bytes, for each thread. The system only uses memory for the part that is needed.
const STACK_SIZE: &str = "16777216";

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(windows)]
    sandbox::load_only_trusted_libraries()?;

    let mut args = std::env::args_os()
        .skip(1)
        .map(|it| it.to_string_lossy().into_owned());
    let first = args.next();

    // Servo starts this same executable again, with this flag, for each web content process.
    if first.as_deref() == Some("--content-process") {
        let token = args.next().ok_or("--content-process needs a token")?;
        sandbox::enter(&token)?;
        lifetime::exit_with_browser()?;
        rustybrowser_media::init();
        servo::run_content_process(token);
        return Ok(());
    }

    if first.as_deref() == Some(rustybrowser_media::decoders::ARGUMENT) {
        let token = args.next().ok_or("a decoder process needs a token")?;
        // This starts the process again, so it comes first.
        #[cfg(unix)]
        sandbox::clean_environment()?;
        rustybrowser_media::system::prepare();
        sandbox::enter(&token)?;
        lifetime::exit_with_browser()?;
        return rustybrowser_media::decoders::run(token);
    }

    // SAFETY: the browser has no other threads yet.
    unsafe {
        // WebRender's threads need more than usual to draw things that are nested deep. Rust only
        // looks at this when the first thread starts, and the sandbox starts one on Windows. Page
        // processes don't get this variable.
        std::env::set_var("RUST_MIN_STACK", STACK_SIZE);
    }
    let updates = updates::Updates::new();
    // A newer version that has started instead reads it for itself.
    let private = (first.as_deref() == Some(private::FLAG))
        .then(|| private::Start::read(args.next(), io::stdin()));
    let door = if private.is_some() {
        None
    } else {
        match door::look(first.as_deref()) {
            door::Found::Somebody => {
                if let Some(updates) = updates {
                    updates.was_no_try();
                }
                return Ok(());
            }
            door::Found::Nobody(door) => door,
        }
    };
    sandbox::check()?;
    let wants_less_motion = less_motion::wants_less_motion();
    // SAFETY: Windows allows this at any time. Elsewhere, the browser has no other threads yet, and
    // those that macOS may have started for the question above don't look for variables.
    unsafe {
        if wants_less_motion {
            std::env::remove_var(sandbox::MOTION);
        } else {
            std::env::set_var(sandbox::MOTION, "1");
        }
    }
    // A private window neither gets sign-ins nor saves any.
    let vault = if private.is_some() {
        vault::Vault::nobody()
    } else {
        vault::start()
    };
    #[cfg(unix)]
    if private.is_some() && std::env::var_os("RUST_LOG").is_none() {
        private::print_nothing()?;
    }
    start_log();
    // A page that doesn't read its messages can't stop the browser this way.
    ipc_channel::ipc::never_wait_for_other_processes();

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| "could not install the TLS crypto provider")?;

    lifetime::tie_children_to_browser()?;
    #[cfg(unix)]
    lifetime::allow_many_open_files();

    if let Some(bytes) = lifetime::memory() {
        constellation::set_memory(bytes);
    }

    net::blocker::block_with(&blocking::BLOCKING);

    let event_loop = EventLoop::with_user_event().build()?;
    let mut app = app::App::new(&event_loop, first, private, vault, updates, door);
    event_loop.run_app(&mut app)?;
    Ok(())
}

/// How long the log may get, in bytes. Pages can cause messages, and mustn't fill up the disk.
const LONGEST_LOG: usize = 100 << 20;

/// Prints what Servo reports, as `RUST_LOG` asks for. Servo's own way to do this would let text from
/// a page, such as the name of a database, control the terminal.
fn start_log() {
    let left = Mutex::new(LONGEST_LOG);
    env_logger::Builder::from_default_env()
        .format(move |log, record| {
            let message = shown_text::clean(&record.args().to_string(), 10_000);
            let (level, source) = (record.level(), record.target());
            let line = format!("[{} {level} {source}] {message}", log.timestamp());
            let mut left = left.lock().unwrap_or_else(PoisonError::into_inner);
            print(log, &line, &mut left)
        })
        .init();
}

fn print(log: &mut impl Write, line: &str, left: &mut usize) -> io::Result<()> {
    if *left == 0 {
        return Ok(());
    }
    *left = left.saturating_sub(line.len());
    writeln!(log, "{line}")?;
    if *left == 0 {
        writeln!(log, "The log is too long, and the rest is left out")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_ends_when_it_is_too_long() {
        let (mut log, mut left) = (Vec::new(), 8);
        for line in ["first", "second", "third"] {
            print(&mut log, line, &mut left).unwrap();
        }
        let end = "The log is too long, and the rest is left out";
        assert_eq!(log, format!("first\nsecond\n{end}\n").as_bytes());
    }
}
