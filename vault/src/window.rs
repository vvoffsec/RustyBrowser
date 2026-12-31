//! The vault's own window. The browser can't look into it or press its buttons.
//!
//! It runs on the program's first thread, because macOS wants that, and the session on another one.
//! The session asks its questions through [`Person`], and the window sends what the person does to
//! the session with [`crate::desk::Command`]. Neither ever waits for the other in a way that keeps
//! the window from drawing.
//!
//! - `person` is what the session sees of the window.
//! - `view` puts everything together and takes the input. Below it are `app` with the `screens`, and
//!   `question`. None of these know the system's windows, so tests use them without any.
//! - `field` takes secrets from the keyboard, and `gate` protects questions from quick clicks.
//! - `beat` knows when the display shows its next picture.
//! - `raster` draws. No graphics driver is loaded: they are big, and Windows would have to let code
//!   into the vault that Microsoft didn't sign.
//!
//! Nothing of this is made before the first time that the window is needed, and everything goes when
//! it closes, except the connection to the system's events. That can be made only once, and the
//! thread sleeps in it from then on.
//!
//! What it can't prevent: on X11, every program can read the keys, the clipboard and the screen. On
//! Wayland, the system decides who can take pictures of the screen, and on Windows and macOS we ask
//! for the window to be left out of them. Programs that are made to help people with disabilities can
//! read what is in the window, except secrets, and press its buttons.

mod app;
mod beat;
mod clipboard;
mod date;
mod field;
pub(crate) mod folders;
mod gate;
mod known_folders;
mod less_motion;
mod look;
mod motion;
mod person;
#[cfg(test)]
mod pictures;
mod question;
mod raster;
mod screens;
mod system;
#[cfg(test)]
mod tests;
mod view;

use std::sync::mpsc::Receiver;
use std::time::Instant;

use self::app::{App, Effect};
use self::clipboard::Clipboard;
use self::folders::Folders;
pub use self::person::Person;
use self::person::{Message, Opener};
use self::system::{Events, Shell, Wake};
use self::view::View;
use crate::desk::{Command, Reply};
use crate::presence;

/// Gives a command to the session. The reply may take minutes, or never come if the session ends.
pub type Send = Box<dyn Fn(Command) -> Receiver<Reply>>;

/// Waits for messages of the session on the program's first thread.
pub struct Window {
    opener: Opener,
    messages: Receiver<Message>,
}

/// The session's side and the window's side.
pub fn new() -> (Person, Window) {
    let (opener, messages) = Opener::new();
    let window = Window {
        opener: opener.clone(),
        messages,
    };
    (Person(opener), window)
}

impl Window {
    /// Returns when the session has ended, which drops its [`Person`].
    pub fn run(self, send: Send) {
        let now = Instant::now();
        let mut all = All {
            opener: self.opener,
            messages: self.messages,
            view: View::new(App::new(send, Folders::standard(), now), now),
            clipboard: Clipboard::default(),
            shell: None,
            is_over: false,
        };
        let mut events = None;
        while !all.is_over {
            all.wait();
            if all.view.size().is_some() && !all.is_over {
                // Without a screen, this fails each time in the same way.
                let events = events.get_or_insert_with(|| Events::new(&all.opener));
                events.run(&mut all);
            }
        }
    }
}

/// Everything that lives as long as the program.
struct All {
    opener: Opener,
    messages: Receiver<Message>,
    view: View,
    clipboard: Clipboard,
    /// Only while the window is open.
    shell: Option<Shell>,
    is_over: bool,
}

impl All {
    /// Sleeps until there is a message. Only before the first window, or if there can't be one.
    fn wait(&mut self) {
        match self.messages.recv() {
            Ok(message) => self.hear(message),
            Err(_) => self.is_over = true,
        }
    }

    fn hear(&mut self, message: Message) {
        self.is_over |= !self.view.hear(message, Instant::now());
    }

    /// Asks the system something that can take a while, as this thread has to draw.
    fn apart(&self, ask: impl FnOnce() -> Message + std::marker::Send + 'static) {
        let opener = self.opener.clone();
        std::thread::spawn(move || opener.send(ask()));
    }

    /// Does what the screens can't do by themselves.
    fn follow_effects(&mut self) {
        let now = Instant::now();
        for effect in std::mem::take(&mut self.view.app.desk.effects) {
            match effect {
                Effect::Copy(text) => {
                    if !self.clipboard.copy(text, clipboard::KEEP_FOR) {
                        let text = "Copying doesn't work here. You can show it and type it.";
                        self.view.app.desk.refuse(text);
                        self.view.refresh(now);
                    }
                }
                // The view does this.
                Effect::Forget | Effect::Guard | Effect::Wait | Effect::Moved => {}
                Effect::LookForMethod => {
                    self.apart(|| Message::CanSetUp(presence::can_set_up()));
                }
                Effect::SetUpMethod => {
                    let handle = self.view.handle;
                    self.apart(move || {
                        Message::SetUp(presence::set_up("unlock your vault", handle))
                    });
                }
            }
        }
    }
}
