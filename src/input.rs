//! Converts winit's input types to Servo's.

use std::str::FromStr;
use std::time::{Duration, Instant};

use servo::{
    Code, CompositionEvent, CompositionState, Cursor, ImeEvent, Key, KeyState, KeyboardEvent,
    Location, Modifiers, MouseButton, NamedKey, WheelDelta, WheelMode,
};
use winit::event::{
    ElementState, Ime, KeyEvent, MouseButton as WinitMouseButton, MouseScrollDelta,
};
use winit::keyboard::{Key as WinitKey, KeyLocation, ModifiersState, PhysicalKey};
use winit::window::CursorIcon;

pub const PIXELS_PER_LINE: f64 = 76.0;

pub fn keyboard_event(event: &KeyEvent, modifiers: ModifiersState) -> KeyboardEvent {
    let state = match event.state {
        ElementState::Pressed => KeyState::Down,
        ElementState::Released => KeyState::Up,
    };
    // Both crates name keys and codes after the W3C UI Events specification.
    let key = match &event.logical_key {
        WinitKey::Character(text) => Key::Character(text.to_string()),
        WinitKey::Named(winit::keyboard::NamedKey::Space) => Key::Character(" ".into()),
        WinitKey::Named(winit::keyboard::NamedKey::Super) => Key::Named(NamedKey::Meta),
        WinitKey::Named(named) => NamedKey::from_str(&format!("{named:?}"))
            .map(Key::Named)
            .unwrap_or(Key::Named(NamedKey::Unidentified)),
        _ => Key::Named(NamedKey::Unidentified),
    };
    let code = match event.physical_key {
        PhysicalKey::Code(winit::keyboard::KeyCode::SuperLeft) => Code::MetaLeft,
        PhysicalKey::Code(winit::keyboard::KeyCode::SuperRight) => Code::MetaRight,
        PhysicalKey::Code(code) => {
            Code::from_str(&format!("{code:?}")).unwrap_or(Code::Unidentified)
        }
        PhysicalKey::Unidentified(_) => Code::Unidentified,
    };
    let location = match event.location {
        KeyLocation::Standard => Location::Standard,
        KeyLocation::Left => Location::Left,
        KeyLocation::Right => Location::Right,
        KeyLocation::Numpad => Location::Numpad,
    };
    KeyboardEvent::new_without_event(
        state,
        key,
        code,
        location,
        self::modifiers(modifiers),
        event.repeat,
        false,
    )
}

pub fn modifiers(state: ModifiersState) -> Modifiers {
    let mut modifiers = Modifiers::empty();
    modifiers.set(Modifiers::SHIFT, state.shift_key());
    modifiers.set(Modifiers::CONTROL, state.control_key());
    modifiers.set(Modifiers::ALT, state.alt_key());
    modifiers.set(Modifiers::META, state.super_key());
    modifiers
}

pub fn mouse_button(button: WinitMouseButton) -> MouseButton {
    match button {
        WinitMouseButton::Left => MouseButton::Primary,
        WinitMouseButton::Middle => MouseButton::Auxiliary,
        WinitMouseButton::Right => MouseButton::Secondary,
        WinitMouseButton::Back => MouseButton::Back,
        WinitMouseButton::Forward => MouseButton::Forward,
        WinitMouseButton::Other(number) => MouseButton::Other(number),
    }
}

pub fn wheel_delta(delta: MouseScrollDelta) -> WheelDelta {
    let (x, y, mode) = match delta {
        MouseScrollDelta::LineDelta(x, y) => (
            f64::from(x) * PIXELS_PER_LINE,
            f64::from(y) * PIXELS_PER_LINE,
            WheelMode::DeltaLine,
        ),
        MouseScrollDelta::PixelDelta(delta) => (delta.x, delta.y, WheelMode::DeltaPixel),
    };
    WheelDelta { x, y, z: 0.0, mode }
}

pub fn cursor_icon(cursor: Cursor) -> CursorIcon {
    match cursor {
        Cursor::Pointer => CursorIcon::Pointer,
        Cursor::Text => CursorIcon::Text,
        Cursor::VerticalText => CursorIcon::VerticalText,
        Cursor::Wait => CursorIcon::Wait,
        Cursor::Progress => CursorIcon::Progress,
        Cursor::Help => CursorIcon::Help,
        Cursor::Crosshair => CursorIcon::Crosshair,
        Cursor::Move => CursorIcon::Move,
        Cursor::NotAllowed | Cursor::NoDrop => CursorIcon::NotAllowed,
        Cursor::Grab => CursorIcon::Grab,
        Cursor::Grabbing => CursorIcon::Grabbing,
        Cursor::EwResize | Cursor::EResize | Cursor::WResize | Cursor::ColResize => {
            CursorIcon::EwResize
        }
        Cursor::NsResize | Cursor::NResize | Cursor::SResize | Cursor::RowResize => {
            CursorIcon::NsResize
        }
        _ => CursorIcon::Default,
    }
}

/// Turns what an input method writes, such as for Japanese, into what pages expect.
#[derive(Default)]
pub struct Composer {
    /// What it shows in the page now, until the person has chosen the final text.
    shown: Option<String>,
    /// winit takes that away just before the final text, but also if the person gives up. This is when.
    taken_away: Option<Instant>,
    /// What the page has already kept, which the system may still call the final text.
    left: Option<String>,
}

/// On Linux, the final text is a message of its own.
const PATIENCE: Duration = Duration::from_millis(50);

impl Composer {
    pub fn hear(&mut self, event: &Ime) -> Vec<ImeEvent> {
        match event {
            Ime::Preedit(text, _) if text.is_empty() => {
                self.taken_away = self.shown.is_some().then(Instant::now);
                vec![]
            }
            Ime::Preedit(text, _) => {
                self.taken_away = None;
                self.left = None;
                let is_new = self.shown.replace(text.clone()).is_none();
                let start = is_new.then(|| compose(CompositionState::Start, ""));
                let update = compose(CompositionState::Update, text);
                start.into_iter().chain([update]).collect()
            }
            Ime::Commit(text) if self.shown.is_some() => self.end(text),
            Ime::Commit(text) if self.left.take().as_ref() == Some(text) => vec![],
            Ime::Commit(text) => vec![ImeEvent::Commit(text.clone())],
            Ime::Disabled => {
                let rest = self.rest();
                let Some(text) = self.shown.take() else {
                    return rest;
                };
                vec![compose(CompositionState::End, &text)]
            }
            Ime::Enabled => vec![],
        }
    }

    /// Ends the word with what the page shows, if there is one.
    pub fn leave(&mut self) -> Option<ImeEvent> {
        self.taken_away = None;
        let shown = self.shown.take()?;
        let end = compose(CompositionState::End, &shown);
        self.left = Some(shown);
        Some(end)
    }

    /// When the person has given up, if the final text doesn't come until then.
    pub fn given_up_at(&self) -> Option<Instant> {
        self.taken_away.map(|at| at + PATIENCE)
    }

    /// Nothing more comes, so the person has given up if nothing is there anymore.
    pub fn rest(&mut self) -> Vec<ImeEvent> {
        if self.taken_away.is_some() {
            self.end("")
        } else {
            vec![]
        }
    }

    /// Pages expect that the field has the final text before they hear of the end.
    fn end(&mut self, text: &str) -> Vec<ImeEvent> {
        *self = Self::default();
        vec![
            compose(CompositionState::Update, text),
            compose(CompositionState::End, text),
        ]
    }
}

fn compose(state: CompositionState, text: &str) -> ImeEvent {
    let data = text.into();
    ImeEvent::Composition(CompositionEvent { state, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a field with "ab" has in it after these, if the person writes at its end, and what the page
    /// hears. None stands for a moment without anything new.
    fn write(composer: &mut Composer, pieces: &[Option<Ime>]) -> (String, String) {
        let (mut written, mut shown, mut heard) = (String::from("ab"), None, String::new());
        for piece in pieces {
            let events = match piece {
                Some(piece) => composer.hear(piece),
                None => composer.rest(),
            };
            for event in events {
                match event {
                    ImeEvent::Commit(text) => {
                        heard += &format!("+{text} ");
                        written += &text;
                    }
                    ImeEvent::Composition(event) => match event.state {
                        CompositionState::Start => {
                            heard += "( ";
                            assert!(shown.replace(String::new()).is_none());
                        }
                        CompositionState::Update => {
                            heard += &format!("{} ", event.data);
                            assert!(shown.replace(event.data).is_some());
                        }
                        // The field only keeps what it has.
                        CompositionState::End => {
                            heard += ") ";
                            assert_eq!(shown.as_ref(), Some(&event.data));
                            written += &shown.take().unwrap();
                        }
                    },
                    ImeEvent::Dismissed => unreachable!(),
                }
            }
        }
        assert!(shown.is_none());
        (written, heard)
    }

    #[test]
    fn the_text_of_an_input_method_stays() {
        let show = |text: &str| Some(Ime::Preedit(text.into(), None));
        let commit = |text: &str| Some(Ime::Commit(text.into()));
        let composer = &mut Composer::default();
        let mut check = |pieces: &[_], written: &str, heard: &str| {
            assert_eq!(write(composer, pieces), (written.into(), heard.into()));
        };
        let pieces = [
            Some(Ime::Enabled),
            show("k"),
            None,
            show("か"),
            show(""),
            commit("蚊"),
            None,
        ];
        check(&pieces, "ab蚊", "( k か 蚊 ) ");
        check(&[show("か"), commit("か"), None], "abか", "( か か ) ");
        // Without anything to show, as for a letter with an accent.
        check(&[show(""), commit("é"), None], "abé", "+é ");
        // The system can take it away a moment before.
        check(
            &[show("か"), show(""), None, commit("か")],
            "abか",
            "( か  ) +か ",
        );
        // The person gives up.
        check(
            &[show("か"), show(""), None, Some(Ime::Disabled)],
            "ab",
            "( か  ) ",
        );
        check(
            &[show("か"), show(""), Some(Ime::Disabled)],
            "ab",
            "( か  ) ",
        );
        // They go somewhere else.
        check(&[show("か"), Some(Ime::Disabled), None], "abか", "( か ) ");
        // The page has ended the word, and the system does it once more.
        let mut composer = Composer::default();
        composer.hear(&Ime::Preedit("か".into(), None));
        assert!(composer.leave().is_some() && composer.leave().is_none());
        composer.hear(&Ime::Preedit("か".into(), None));
        assert!(composer.leave().is_some());
        let late = [show(""), commit("か"), Some(Ime::Disabled), None];
        assert_eq!(write(&mut composer, &late), ("ab".into(), "".into()));
        let pieces = [commit("か"), None];
        assert_eq!(
            write(&mut composer, &pieces),
            ("abか".into(), "+か ".into())
        );
    }
}
