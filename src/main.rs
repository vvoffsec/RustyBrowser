//! RustyBrowser: a security-focused desktop web browser built on Servo.

mod app;
mod input;
mod lifetime;
mod policy;
mod sandbox;

use std::error::Error;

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
    let start_url = policy::parse_address(first.as_deref().unwrap_or(START_PAGE))?;

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| "could not install the TLS crypto provider")?;

    lifetime::tie_children_to_browser()?;

    let event_loop = EventLoop::with_user_event().build()?;
    let mut app = app::App::new(&event_loop, start_url);
    event_loop.run_app(&mut app)?;
    Ok(())
}
