//! RustyBrowser: a security-focused desktop web browser built on Servo.

mod app;
mod input;
mod lifetime;
mod pace;
mod policy;
mod sandbox;
mod shown_text;

use std::error::Error;
use std::io::Write;

use winit::event_loop::EventLoop;

const START_PAGE: &str = "https://servo.org/";

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(windows)]
    sandbox::load_only_trusted_libraries()?;

    let mut args = std::env::args().skip(1);
    let first = args.next();

    // Servo starts this same executable again, with this flag, for each web content process.
    if first.as_deref() == Some("--content-process") {
        let token = args.next().ok_or("--content-process needs a token")?;
        sandbox::enter(&token)?;
        lifetime::exit_with_browser()?;
        servo::run_content_process(token);
        return Ok(());
    }

    sandbox::check()?;
    start_log();
    // A page that doesn't read its messages can't stop the browser this way.
    ipc_channel::ipc::never_wait_for_other_processes();
    let start_url = policy::parse_address(first.as_deref().unwrap_or(START_PAGE))?;

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| "could not install the TLS crypto provider")?;

    lifetime::tie_children_to_browser()?;
    #[cfg(unix)]
    lifetime::allow_many_open_files();

    let event_loop = EventLoop::with_user_event().build()?;
    let mut app = app::App::new(&event_loop, start_url);
    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Prints what Servo reports, as `RUST_LOG` asks for. Servo's own way to do this would let text from
/// a page, such as the name of a database, control the terminal.
fn start_log() {
    env_logger::Builder::from_default_env()
        .format(|log, record| {
            let message = shown_text::clean(&record.args().to_string(), 10_000);
            let (level, source) = (record.level(), record.target());
            writeln!(log, "[{} {level} {source}] {message}", log.timestamp())
        })
        .init();
}
