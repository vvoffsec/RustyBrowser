//! The side of the window that the session sees. It passes each question to the window's thread, and
//! waits there for the answer.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use winit::event_loop::EventLoopProxy;

use super::Wake;
use crate::presence::{self, Method, Sealed};
use crate::secret::{Key, SecretString};
use crate::session::{Agreed, Choice, Limit, Question, Surroundings, Unsealed};
use crate::setup::Notices;
use crate::sites::Shown;
use crate::{Error, Result};

const LOOK_AT_LIMIT: Duration = Duration::from_millis(100);

pub enum Message {
    Ask(Ask),
    /// Nobody waits for the answer to the last question any more.
    Close,
    Backups(Result<Notices>),
    /// The vault has locked itself, or the browser did it.
    Locked,
    /// Open the window with everything that is in the vault, or bring it to the front.
    Show,
    /// Bring an open question to the front.
    Raise,
    /// Whether the person wants dark windows. Otherwise the system decides.
    Theme(Option<bool>),
    /// What was in the clipboard, if it was text, with the number of the request.
    Pasted(u64, Option<SecretString>),
    /// The display has shown a picture that was drawn when [`super::view::View::unseen`] was this.
    Shown(u64),
    /// Whether Windows Hello could be set up.
    CanSetUp(bool),
    /// Windows Hello was set up, or not.
    SetUp(Result<Method>),
    End,
}

pub struct Ask {
    pub what: What,
    /// Dropping this is a no.
    pub answer: SyncSender<Answer>,
}

pub enum What {
    Password {
        question: Question,
        was_wrong: bool,
    },
    Unseal {
        question: Question,
        method: Method,
        /// The person has just closed the system's own prompt.
        was_closed: bool,
    },
    Agree(Question),
    Choose {
        page: Shown,
        choices: Vec<Choice>,
    },
}

pub enum Answer {
    Password(SecretString),
    /// Go on with Windows Hello or Touch ID. With the native handle of the window, or 0.
    UseMethod(isize),
    UsePassword,
    Yes,
    /// Not on this website, and don't ask again.
    Never,
    Choice(usize),
    No,
}

/// Reaches the window's thread from everywhere else.
#[derive(Clone)]
pub struct Opener {
    messages: Sender<Message>,
    /// Only there once the first window was needed. Until then, its thread waits for the messages
    /// themselves.
    pub waker: Arc<Mutex<Option<EventLoopProxy<Wake>>>>,
}

impl Opener {
    pub fn new() -> (Self, Receiver<Message>) {
        let (messages, receiver) = channel();
        let waker = Arc::default();
        (Self { messages, waker }, receiver)
    }

    pub fn send(&self, message: Message) {
        // If the window's thread has ended, the whole program is about to.
        let _ = self.messages.send(message);
        let waker = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waker) = &*waker {
            let _ = waker.send_event(Wake::Message);
        }
    }
}

/// Asks the person in the vault's window. The window's thread ends when this is dropped.
pub struct Person(pub Opener);

impl Person {
    /// `None` if the person said no, or can't answer any more.
    fn ask(&self, what: What, is_over: impl Fn() -> bool) -> Option<Answer> {
        let (answer, answers) = sync_channel(1);
        self.0.send(Message::Ask(Ask { what, answer }));
        loop {
            match answers.recv_timeout(LOOK_AT_LIMIT) {
                Ok(Answer::No) | Err(RecvTimeoutError::Disconnected) => return None,
                Ok(answer) => return Some(answer),
                Err(RecvTimeoutError::Timeout) if is_over() => {
                    self.0.send(Message::Close);
                    return None;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// `open` shows the system's own prompt. While that is open, nobody looks at the limit: there is
    /// no way to close it from here. The session doesn't take an answer after the limit.
    fn unseal_with(
        &self,
        question: &Question,
        method: Method,
        open: impl Fn(isize) -> Result<Key>,
        is_over: impl Fn() -> bool,
    ) -> Unsealed {
        let mut was_closed = false;
        loop {
            let what = What::Unseal {
                question: question.clone(),
                method,
                was_closed,
            };
            let window = match self.ask(what, &is_over) {
                Some(Answer::UseMethod(window)) => window,
                Some(Answer::UsePassword) => return Unsealed::UsePassword,
                _ => return Unsealed::Declined,
            };
            let opened = open(window);
            if is_over() {
                self.0.send(Message::Close);
                return Unsealed::Declined;
            }
            match opened {
                Ok(key) => {
                    self.0.send(Message::Close);
                    return Unsealed::Key(key);
                }
                Err(Error::Refused(_)) => was_closed = true,
                Err(_) => return Unsealed::UsePassword,
            }
        }
    }
}

impl Drop for Person {
    fn drop(&mut self) {
        self.0.send(Message::End);
    }
}

impl Surroundings for Person {
    fn password(
        &mut self,
        question: &Question,
        was_wrong: bool,
        limit: &Limit,
    ) -> Option<SecretString> {
        let question = question.clone();
        let what = What::Password {
            question,
            was_wrong,
        };
        match self.ask(what, || limit.is_over(self.time())) {
            Some(Answer::Password(password)) => Some(password),
            _ => None,
        }
    }

    fn method(&self) -> Option<Method> {
        presence::find()
    }

    fn seal(&mut self, key: &Key) -> Option<Sealed> {
        presence::seal(key).ok()
    }

    fn unseal(&mut self, question: &Question, sealed: &Sealed, limit: &Limit) -> Unsealed {
        let Some(method) = presence::find() else {
            return Unsealed::UsePassword;
        };
        self.unseal_with(
            question,
            method,
            |window| presence::open(sealed, "unlock your vault", window),
            || limit.is_over(self.time()),
        )
    }

    fn agrees(&mut self, question: &Question, limit: &Limit) -> Agreed {
        match self.ask(What::Agree(question.clone()), || limit.is_over(self.time())) {
            Some(Answer::Yes) => Agreed::Yes,
            Some(Answer::Never) => Agreed::Never,
            _ => Agreed::No,
        }
    }

    fn choose(&mut self, page: &Shown, choices: &[Choice], limit: &Limit) -> Option<usize> {
        let what = What::Choose {
            page: page.clone(),
            choices: choices.to_vec(),
        };
        match self.ask(what, || limit.is_over(self.time())) {
            Some(Answer::Choice(place)) => Some(place),
            _ => None,
        }
    }

    fn hears_about_backups(&mut self, found: Result<Notices>) {
        self.0.send(Message::Backups(found));
    }

    fn hears_about_lock(&mut self) {
        self.0.send(Message::Locked);
    }

    fn show_window(&mut self) {
        self.0.send(Message::Show);
    }

    fn raiser(&self) -> Box<dyn Fn() + Send> {
        let opener = self.0.clone();
        Box::new(move || opener.send(Message::Raise))
    }

    fn set_theme(&mut self, is_dark: Option<bool>) {
        self.0.send(Message::Theme(is_dark));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::thread;

    use super::*;

    fn person() -> (Person, Receiver<Message>) {
        let (opener, messages) = Opener::new();
        (Person(opener), messages)
    }

    fn next(messages: &Receiver<Message>) -> Ask {
        match messages.recv().unwrap() {
            Message::Ask(ask) => ask,
            _ => panic!("not a question"),
        }
    }

    #[test]
    fn the_limit_closes_the_question() {
        let (person, messages) = person();
        let looks = Cell::new(0);
        let answer = person.ask(What::Agree(Question::ExportCsv), || {
            looks.set(looks.get() + 1);
            looks.get() == 3
        });
        assert!(answer.is_none());
        let ask = next(&messages);
        assert!(matches!(messages.recv(), Ok(Message::Close)));
        // An answer after that goes nowhere.
        assert!(ask.answer.try_send(Answer::Yes).is_err());
    }

    #[test]
    fn a_question_that_nobody_shows_is_a_no() {
        let (person, messages) = person();
        let window = thread::spawn(move || {
            drop(next(&messages));
            next(&messages).answer.send(Answer::No).unwrap();
            next(&messages).answer.send(Answer::Yes).unwrap();
            // Then the whole thread is gone.
        });
        let ask = || person.ask(What::Agree(Question::ExportCsv), || false);
        assert!(ask().is_none());
        assert!(ask().is_none());
        assert!(matches!(ask(), Some(Answer::Yes)));
        window.join().unwrap();
        assert!(ask().is_none());
    }

    #[test]
    fn a_lock_wakes_the_window() {
        let (mut person, messages) = person();
        person.hears_about_lock();
        assert!(matches!(messages.try_recv(), Ok(Message::Locked)));
    }

    #[test]
    fn only_a_key_unlocks() {
        let (person, messages) = person();
        let window = thread::spawn(move || {
            let mut closed = Vec::new();
            for answer in [
                Answer::Yes,
                Answer::No,
                Answer::UsePassword,
                Answer::UseMethod(7),
                Answer::UseMethod(7),
                Answer::UseMethod(7),
                Answer::UseMethod(7),
            ] {
                // Skips that the last question was closed.
                let ask = (messages.iter())
                    .find_map(|message| match message {
                        Message::Ask(ask) => Some(ask),
                        _ => None,
                    })
                    .unwrap();
                if let What::Unseal { was_closed, .. } = ask.what {
                    closed.push(was_closed);
                }
                ask.answer.send(answer).unwrap();
            }
            closed
        });
        let unseal = |open: &dyn Fn(isize) -> Result<Key>, is_over: &dyn Fn() -> bool| {
            let question = Question::UnlockByPerson;
            person.unseal_with(&question, Method::TouchId, open, is_over)
        };
        let never = |_| -> Result<Key> { panic!("the person didn't choose this") };
        assert!(matches!(unseal(&never, &|| false), Unsealed::Declined));
        assert!(matches!(unseal(&never, &|| false), Unsealed::Declined));
        assert!(matches!(unseal(&never, &|| false), Unsealed::UsePassword));
        // Doesn't work now.
        let broken = |_| Err(Error::Unsupported("test"));
        assert!(matches!(unseal(&broken, &|| false), Unsealed::UsePassword));
        // The first time the person closes the prompt, and then they do it.
        let tries = Cell::new(0);
        let second = |window| {
            assert_eq!(window, 7);
            tries.set(tries.get() + 1);
            if tries.get() == 1 {
                Err(Error::Refused("closed"))
            } else {
                Ok(Key::random())
            }
        };
        assert!(matches!(unseal(&second, &|| false), Unsealed::Key(_)));
        // Too late.
        let late = |_| Ok(Key::random());
        assert!(matches!(unseal(&late, &|| true), Unsealed::Declined));
        let closed = window.join().unwrap();
        assert_eq!(closed, [false, false, false, false, false, true, false]);
    }
}
