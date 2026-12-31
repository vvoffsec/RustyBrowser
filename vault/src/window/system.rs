//! The system's side of the window: opening it, its events, and putting the pixels on the screen.

use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use accesskit_winit::{Adapter, WindowEvent as AccessEvent};
use egui::{Pos2, Vec2};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, KeyCode, NamedKey, PhysicalKey};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon, ImePurpose, Theme, UserAttentionType, Window, WindowId};

use super::beat::Beat;
use super::less_motion::wants_less_motion;
use super::person::{Message, Opener};
use super::view::{Input, Size, View};
use super::{All, clipboard};

/// How far one step of a mouse wheel goes, in points.
const WHEEL_STEP: f32 = 50.0;

/// What other threads can wake the window's thread for.
pub enum Wake {
    Message,
    Access(AccessEvent),
}

impl From<accesskit_winit::Event> for Wake {
    fn from(event: accesskit_winit::Event) -> Self {
        Self::Access(event.window_event)
    }
}

/// The connection to the system's events. There can be only one in a process.
pub struct Events {
    system: Option<EventLoop<Wake>>,
    opener: Opener,
}

impl Events {
    pub fn new(opener: &Opener) -> Self {
        let mut builder = EventLoop::with_user_event();
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            // The menu could end the whole vault, and the browser is what belongs in the Dock.
            builder
                .with_activation_policy(ActivationPolicy::Accessory)
                .with_default_menu(false);
        }
        Self {
            system: (has_libraries().then(|| builder.build().ok())).flatten(),
            opener: opener.clone(),
        }
    }

    /// Shows the window whenever somebody needs it, until the session has ended. Returns earlier only
    /// if there is no way to show it.
    ///
    /// This doesn't return when the window closes. Windows destroys it only while somebody handles
    /// its messages, and other programs wait for the answers of winit's own hidden window.
    pub fn run(&mut self, all: &mut All) {
        if let Some(system) = &mut self.system {
            let waker = system.create_proxy();
            let set_waker = |waker| {
                *(self.opener.waker.lock()).unwrap_or_else(PoisonError::into_inner) = waker;
            };
            set_waker(Some(waker));
            // Everything that went wrong ends in the same way.
            let _ = system.run_app_on_demand(all);
            set_waker(None);
        }
        all.give_up();
    }
}

/// Linux keeps what the window needed for the next time, which may be tomorrow.
fn give_back_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: only affects memory that nothing uses, and may be called at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// winit panics without the libraries for keyboards, and that would end the whole vault.
#[cfg(target_os = "linux")]
fn has_libraries() -> bool {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|name| !name.is_empty());
    xkbcommon_dl::xkbcommon_option().is_some()
        && (is_wayland || xkbcommon_dl::x11::xkbcommon_x11_option().is_some())
}

#[cfg(not(target_os = "linux"))]
fn has_libraries() -> bool {
    true
}

/// The look of the frame around the window, or `None` for the system's own. On Linux, winit doesn't
/// know what that is, so the window is light then, and the frame has to be too.
fn frame(chosen_dark: Option<bool>) -> Option<Theme> {
    let is_dark = chosen_dark.or(cfg!(target_os = "linux").then_some(false))?;
    Some(if is_dark { Theme::Dark } else { Theme::Light })
}

type Surface = softbuffer::Surface<Rc<Window>, Rc<Window>>;

pub struct Shell {
    // In this order, because the adapter and the surface belong to the window.
    adapter: Adapter,
    surface: Surface,
    /// Softbuffer can only give its memory back while this is there.
    context: softbuffer::Context<Rc<Window>>,
    window: Rc<Window>,
    size: LogicalSize<f32>,
    has_question: bool,
    cursor: egui::CursorIcon,
    /// As [`View::chosen_dark`], for the frame around the window, which is from the system.
    chosen_dark: Option<bool>,
    text_at: Option<TextAt>,
    secure_input: Option<SecureInput>,
    beat: Beat,
    /// The display shows no other picture before this.
    next_picture: Instant,
    /// The last number for [`Message::Shown`].
    asked: Option<u64>,
    answers: Answers,
    /// [`View::secrets`] of the last picture.
    secrets: usize,
}

/// A Wayland compositor asks for the next picture once it shows the last one. But winit doesn't ask it
/// about a picture while it still has to answer for one before that.
#[derive(Default)]
struct Answers {
    is_awaited: bool,
    /// The number for [`Message::Shown`] of the picture that the next answer is for.
    number: Option<u64>,
}

impl Answers {
    /// A picture was sent. It may have a number that nobody has seen yet.
    fn sent(&mut self, number: Option<u64>) {
        let is_for_this = !std::mem::replace(&mut self.is_awaited, true);
        if is_for_this || self.number != number {
            self.number = number.filter(|_| is_for_this);
        }
    }

    /// Returns what the person can see now.
    fn came(&mut self) -> Option<u64> {
        self.is_awaited = false;
        self.number.take()
    }
}

/// Where an input method shows what it does.
#[derive(Clone, Copy, PartialEq)]
enum TextAt {
    Secret,
    Field(egui::Rect),
}

fn wanted_size(view: &View, size: Size) -> LogicalSize<f32> {
    match size {
        Size::Full => LogicalSize::new(980.0, 700.0),
        // As a rule, everything can be seen without scrolling.
        Size::Small => LogicalSize::new(520.0, view.height().clamp(480.0, 760.0).round()),
    }
}

impl Shell {
    fn open(
        events: &ActiveEventLoop,
        opener: &Opener,
        size: LogicalSize<f32>,
        smallest: LogicalSize<f32>,
        chosen_dark: Option<bool>,
    ) -> Option<Self> {
        let attributes = Window::default_attributes()
            .with_title("RustyBrowser vault")
            .with_inner_size(size)
            .with_min_inner_size(smallest)
            .with_theme(frame(chosen_dark))
            // Screen readers have to be connected first.
            .with_visible(false)
            .with_content_protected(true);
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            attributes.with_name("rustybrowser-vault", "vault")
        };
        let window = Rc::new(events.create_window(attributes).ok()?);
        // Some systems take the question only from a window that is there already.
        window.set_content_protected(true);
        let waker = (opener.waker.lock()).unwrap_or_else(PoisonError::into_inner);
        let adapter = Adapter::with_event_loop_proxy(events, &window, waker.clone()?);
        let context = softbuffer::Context::new(window.clone()).ok()?;
        let surface = Surface::new(&context, window.clone()).ok()?;
        Some(Self {
            adapter,
            surface,
            context,
            beat: Beat::of(&window),
            next_picture: Instant::now(),
            asked: None,
            answers: Answers::default(),
            secrets: 0,
            window,
            size,
            has_question: false,
            cursor: egui::CursorIcon::Default,
            chosen_dark,
            text_at: None,
            secure_input: None,
        })
    }

    fn handle(&self) -> isize {
        match self.window.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        }
    }

    /// `draw` gets all pixels of the window, unless it's minimized. Nothing if the window is broken.
    fn paint(&mut self, draw: impl FnOnce(&mut [u32])) -> Option<()> {
        let now = Instant::now();
        self.beat.follow(&self.window, now);
        self.next_picture = self.beat.next(now);
        let PhysicalSize { width, height } = self.window.inner_size();
        let sides = NonZeroU32::new(width).zip(NonZeroU32::new(height));
        let Some((wide, high)) = sides else {
            return Some(());
        };
        self.surface.resize(wide, high).ok()?;
        let mut buffer = self.surface.buffer_mut().ok()?;
        draw(&mut buffer);
        self.window.pre_present_notify();
        buffer.present().ok()
    }

    fn is_wayland(&self) -> bool {
        let handle = self.window.window_handle().map(|handle| handle.as_raw());
        matches!(handle, Ok(RawWindowHandle::Wayland(_)))
    }

    fn come_to_front(&self) {
        self.window.set_minimized(false);
        self.window.focus_window();
        // If the system doesn't let us, the person sees that something waits for them.
        let attention = UserAttentionType::Informational;
        self.window.request_user_attention(Some(attention));
    }
}

impl All {
    /// Whether something secret was in the last picture and isn't any more.
    fn has_lost_secrets(&self) -> bool {
        let shows = self.shell.as_ref().map_or(0, |shell| shell.secrets);
        self.view.is_other || self.view.secrets() < shows
    }

    fn draw(&mut self) -> Option<()> {
        let has_lost_secrets = self.has_lost_secrets();
        let shell = self.shell.as_mut()?;
        shell.secrets = self.view.secrets();
        self.view.is_other = false;
        // The last pictures stay in its memory, which the display can read. So that goes, but only
        // once there is a new picture. A Mac gets new memory each time, and would keep the old layer.
        let _old = if has_lost_secrets && !cfg!(target_os = "macos") {
            let new = Surface::new(&shell.context, shell.window.clone()).ok()?;
            Some(std::mem::replace(&mut shell.surface, new))
        } else {
            None
        };
        shell.paint(|pixels| self.view.draw(pixels))?;
        // Also if it's minimized. It comes back with a new size, and is drawn then.
        self.view.is_changed = false;
        let number = self.view.unseen();
        if shell.is_wayland() {
            shell.answers.sent(number);
            if number.is_some() {
                shell.window.request_redraw();
            }
        } else if let Some(number) = number {
            self.wait_until_shown(number);
        }
        Some(())
    }

    /// The display may hang, and then the picture was only sent. The time to read it begins later. For
    /// Wayland, see [`Answers`].
    fn wait_until_shown(&mut self, number: u64) {
        let Some(shell) = &mut self.shell else {
            return;
        };
        // Only once, or on Windows a thread would wait for each picture of something that moves.
        if shell.asked.replace(number) == Some(number) {
            return;
        }
        // Apart, because nobody knows how long this takes if something is wrong.
        #[cfg(windows)]
        self.apart(move || {
            // SAFETY: takes nothing. It returns once everything that was drawn is on the screen.
            unsafe { windows_sys::Win32::Graphics::Dwm::DwmFlush() };
            Message::Shown(number)
        });
        #[cfg(not(windows))]
        {
            // An X server answers one after the other, so it has drawn the picture before this. A Mac
            // has no such question.
            let _ = shell.window.inner_size();
            self.view.painted(Instant::now());
        }
    }

    /// Before the next key.
    fn drop_accent(&mut self) {
        if std::mem::take(&mut self.view.drops_accent)
            && let Some(shell) = &self.shell
        {
            shell.window.reset_dead_keys();
        }
    }

    fn open(
        &mut self,
        events: &ActiveEventLoop,
        size: LogicalSize<f32>,
        smallest: LogicalSize<f32>,
    ) -> Option<()> {
        let shell = Shell::open(events, &self.opener, size, smallest, self.view.chosen_dark)?;
        let shell = self.shell.insert(shell);
        let now = Instant::now();
        self.view.handle = shell.handle();
        let pixels = shell.window.inner_size();
        let scale = shell.window.scale_factor() as f32;
        self.view
            .set_dark(events.system_theme() == Some(Theme::Dark), now);
        self.view.set_still(wants_less_motion(), now);
        self.view.resize(pixels.into(), scale, now);
        // So that the window doesn't start empty.
        self.draw()?;
        let shell = self.shell.as_ref()?;
        shell.window.set_visible(true);
        shell.come_to_front();
        shell.window.request_redraw();
        Some(())
    }

    /// The window can't be opened, or is broken.
    fn give_up(&mut self) {
        self.shell = None;
        self.view.give_up();
    }

    /// Until it's needed again, there is only the connection to the system's events.
    fn close(&mut self) {
        self.view.close_all();
        // The system may keep the last picture for a while, so it's an empty one.
        let _ = self.draw();
        self.shell = None;
        give_back_memory();
    }

    /// Brings the system's window in line with the view.
    fn update_shell(&mut self, events: &ActiveEventLoop) {
        self.drop_accent();
        let kind = self.view.size().filter(|_| !self.is_over);
        if kind.is_none() && self.shell.is_some() {
            self.close();
        }
        if self.is_over {
            events.exit();
        }
        let Some(kind) = kind else {
            return;
        };
        let size = wanted_size(&self.view, kind);
        let smallest = LogicalSize::from(kind.smallest());
        if self.shell.is_none() && self.open(events, size, smallest).is_none() {
            self.give_up();
        }
        // The system may not ask for a picture for hours, if nobody sees the window.
        if self.shell.is_some() && self.has_lost_secrets() && self.draw().is_none() {
            self.give_up();
        }
        let Some(shell) = &mut self.shell else {
            return;
        };
        // Small windows only grow, so that nothing jumps from one question to the next.
        if shell.size.width != size.width || shell.size.height < size.height {
            shell.size = size;
            // Before the size, which may be below the last one of these.
            shell.window.set_min_inner_size(Some(smallest));
            // On some systems the answer comes at once, and on the others as an event.
            if let Some(new) = shell.window.request_inner_size(size) {
                let scale = shell.window.scale_factor() as f32;
                self.view.resize(new.into(), scale, Instant::now());
            }
        }
        let has_question = self.view.has_question();
        if std::mem::take(&mut self.view.wants_front) || has_question && !shell.has_question {
            shell.come_to_front();
        }
        shell.has_question = has_question;
        if let Some(access) = self.view.access.take() {
            shell.adapter.update_if_active(|| access);
        }
        let cursor = self.view.cursor();
        if shell.cursor != cursor {
            shell.cursor = cursor;
            shell.window.set_cursor(match cursor {
                egui::CursorIcon::PointingHand => CursorIcon::Pointer,
                egui::CursorIcon::Text => CursorIcon::Text,
                _ => CursorIcon::Default,
            });
        }
        if shell.chosen_dark != self.view.chosen_dark {
            shell.chosen_dark = self.view.chosen_dark;
            shell.window.set_theme(frame(shell.chosen_dark));
            let is_dark = events.system_theme() == Some(Theme::Dark);
            self.view.set_dark(is_dark, Instant::now());
        }
        let is_secret = self.view.wants_secret();
        let text_at = if is_secret {
            Some(TextAt::Secret)
        } else {
            self.view.text_at().map(TextAt::Field)
        };
        if shell.text_at != text_at {
            shell.text_at = text_at;
            // An X11 input method would need a variable that the vault doesn't get. The one inside
            // Xlib only adds accents to letters, as winit does, but keeps an unfinished one unseen.
            let is_x11 = cfg!(target_os = "linux") && !shell.is_wayland();
            shell.window.set_ime_allowed(text_at.is_some() && !is_x11);
            shell.window.set_ime_purpose(if is_secret {
                ImePurpose::Password
            } else {
                ImePurpose::Normal
            });
            if let Some(TextAt::Field(rect)) = text_at {
                shell.window.set_ime_cursor_area(
                    LogicalPosition::new(rect.min.x, rect.min.y),
                    LogicalSize::new(rect.width(), rect.height()),
                );
            }
        }
        let is_needed = is_secret && shell.window.has_focus();
        if is_needed != shell.secure_input.is_some() {
            shell.secure_input = is_needed.then(SecureInput::new);
        }
        if self.view.is_changed && Instant::now() >= shell.next_picture {
            shell.window.request_redraw();
        }
    }
}

impl ApplicationHandler<Wake> for All {
    /// The window opens in `about_to_wait`.
    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn user_event(&mut self, _: &ActiveEventLoop, wake: Wake) {
        match wake {
            // `about_to_wait` takes the messages.
            Wake::Message => {}
            // egui always says everything, so the next update is a complete one.
            Wake::Access(AccessEvent::InitialTreeRequested) => self.view.refresh(Instant::now()),
            Wake::Access(AccessEvent::ActionRequested(request)) => {
                self.view.input(Input::Access(request), Instant::now());
            }
            Wake::Access(AccessEvent::AccessibilityDeactivated) => {}
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let now = Instant::now();
        // The last window may still have something to say.
        let Some(shell) = (self.shell.as_mut()).filter(|shell| shell.window.id() == id) else {
            return;
        };
        shell.adapter.process_event(&shell.window, &event);
        let view = &mut self.view;
        let scale = shell.window.scale_factor();
        match event {
            WindowEvent::RedrawRequested => {
                if let Some(number) = shell.answers.came() {
                    view.hear(Message::Shown(number), now);
                }
                if self.draw().is_none() {
                    self.give_up();
                }
            }
            WindowEvent::Resized(size) => view.resize(size.into(), scale as f32, now),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let size = shell.window.inner_size();
                view.resize(size.into(), scale_factor as f32, now);
            }
            WindowEvent::Moved(_) => view.moved(now),
            WindowEvent::ThemeChanged(theme) => view.set_dark(theme == Theme::Dark, now),
            WindowEvent::Focused(is_focused) => {
                view.focus(is_focused, now);
                // The person may come back from the system's settings. Nothing is read when they
                // leave, as a slow disk would keep what was shown on the screen.
                if is_focused {
                    view.set_still(wants_less_motion(), now);
                }
            }
            WindowEvent::Occluded(is_covered) => view.cover(is_covered, now),
            WindowEvent::CloseRequested => view.close_button(now),
            WindowEvent::DroppedFile(path) => view.input(Input::Dropped(path), now),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: true,
                ..
            } if event.state == ElementState::Pressed => {
                view.input(Input::Held(which(&event)), now);
            }
            WindowEvent::KeyboardInput { event, .. } => self.key(&event, now),
            WindowEvent::ModifiersChanged(modifiers) => {
                let state = modifiers.state();
                view.input(Input::Modifiers(modifiers_of(state)), now);
            }
            WindowEvent::Ime(Ime::Preedit(text, _)) => view.input(Input::Composing(&text), now),
            WindowEvent::Ime(Ime::Commit(text)) => view.input(Input::Composed(&text), now),
            WindowEvent::CursorMoved { position, .. } => {
                let position = Pos2::new(position.x as f32, position.y as f32);
                view.input(Input::PointerMoved(position), now);
            }
            WindowEvent::CursorLeft { .. } => view.input(Input::PointerGone, now),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    winit::event::MouseButton::Left => egui::PointerButton::Primary,
                    winit::event::MouseButton::Right => egui::PointerButton::Secondary,
                    _ => return,
                };
                let is_pressed = state == ElementState::Pressed;
                view.input(Input::Button { button, is_pressed }, now);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let delta = match delta {
                    MouseScrollDelta::LineDelta(x, y) => Vec2::new(x, y) * WHEEL_STEP,
                    MouseScrollDelta::PixelDelta(delta) => {
                        let delta = delta.to_logical::<f32>(scale);
                        Vec2::new(delta.x, delta.y)
                    }
                };
                view.input(Input::Wheel(delta), now);
            }
            WindowEvent::Touch(touch) => {
                let position = Pos2::new(touch.location.x as f32, touch.location.y as f32);
                view.input(Input::PointerMoved(position), now);
                let button = egui::PointerButton::Primary;
                match touch.phase {
                    TouchPhase::Started => {
                        let is_pressed = true;
                        view.input(Input::Button { button, is_pressed }, now);
                    }
                    TouchPhase::Moved => {}
                    TouchPhase::Ended => {
                        let is_pressed = false;
                        view.input(Input::Button { button, is_pressed }, now);
                        view.input(Input::PointerGone, now);
                    }
                    TouchPhase::Cancelled => {
                        view.input(Input::PointerGone, now);
                        let is_pressed = false;
                        view.input(Input::Button { button, is_pressed }, now);
                    }
                }
            }
            _ => {}
        }
        self.drop_accent();
    }

    /// Runs after all events that were waiting, and before the first sleep.
    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        // Whoever sends one after this sees the waker. The first ones may have come before it.
        while let Ok(message) = self.messages.try_recv() {
            self.hear(message);
        }
        let now = Instant::now();
        self.view.wake(now);
        self.follow_effects();
        self.update_shell(events);
        if events.exiting() {
            // On Windows, winit sleeps once more before it exits, and nothing would wake it.
            events.set_control_flow(ControlFlow::Poll);
            return;
        }
        let later = self.view.wake_at();
        let wake_at = match &self.shell {
            Some(shell) => {
                let picture = self.view.is_changed.then_some(shell.next_picture);
                shell.beat.wake_at(now, picture, later)
            }
            None => later.map(|at| at.max(now + Duration::from_millis(5))),
        };
        events.set_control_flow(wake_at.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

impl All {
    fn key(&mut self, event: &KeyEvent, now: Instant) {
        let which = which(event);
        let is_pressed = event.state == ElementState::Pressed;
        let key = key_of(event);
        match event.logical_key {
            _ if !is_pressed || event.text.is_some() => {}
            Key::Dead(_) | Key::Named(NamedKey::Compose) => {
                return self.view.input(Input::Accent { is_waiting: true }, now);
            }
            // X11 drops an accent together with a letter that doesn't go with it.
            Key::Unidentified(_) => self.view.input(Input::Accent { is_waiting: false }, now),
            _ => {}
        }
        self.view.input(
            Input::Key {
                which,
                key,
                text: event.text.as_deref(),
                is_pressed,
                is_repeated: event.repeat,
            },
            now,
        );
        // The modifiers are the view's.
        if is_pressed
            && !event.repeat
            && let Some(number) = self.view.wants_paste(which, key)
        {
            self.apart(move || Message::Pasted(number, clipboard::paste()));
        }
    }
}

/// The number of a key on the keyboard.
fn which(event: &KeyEvent) -> u32 {
    match event.physical_key {
        PhysicalKey::Code(code) => code as u32,
        // Only to tell them apart, so it does no harm if two get the same number.
        PhysicalKey::Unidentified(_) => u32::MAX,
    }
}

fn modifiers_of(state: winit::keyboard::ModifiersState) -> egui::Modifiers {
    let is_mac = cfg!(target_os = "macos");
    egui::Modifiers {
        alt: state.alt_key(),
        ctrl: state.control_key(),
        shift: state.shift_key(),
        mac_cmd: is_mac && state.super_key(),
        command: if is_mac {
            state.super_key()
        } else {
            state.control_key()
        },
    }
}

/// What the key is for egui. For the letters of other alphabets, it's the one that is in this place
/// on an English keyboard, so that copying and pasting works with them.
fn key_of(event: &KeyEvent) -> Option<egui::Key> {
    let from_text = match &event.logical_key {
        Key::Named(named) => named_key(*named),
        Key::Character(text) => egui::Key::from_name(text),
        _ => None,
    };
    let PhysicalKey::Code(code) = event.physical_key else {
        return from_text;
    };
    from_text.or(match code {
        KeyCode::KeyA => Some(egui::Key::A),
        KeyCode::KeyC => Some(egui::Key::C),
        KeyCode::KeyV => Some(egui::Key::V),
        KeyCode::KeyX => Some(egui::Key::X),
        KeyCode::KeyZ => Some(egui::Key::Z),
        _ => None,
    })
}

fn named_key(key: NamedKey) -> Option<egui::Key> {
    Some(match key {
        NamedKey::Enter => egui::Key::Enter,
        NamedKey::Tab => egui::Key::Tab,
        NamedKey::Space => egui::Key::Space,
        NamedKey::ArrowDown => egui::Key::ArrowDown,
        NamedKey::ArrowLeft => egui::Key::ArrowLeft,
        NamedKey::ArrowRight => egui::Key::ArrowRight,
        NamedKey::ArrowUp => egui::Key::ArrowUp,
        NamedKey::End => egui::Key::End,
        NamedKey::Home => egui::Key::Home,
        NamedKey::PageDown => egui::Key::PageDown,
        NamedKey::PageUp => egui::Key::PageUp,
        NamedKey::Backspace => egui::Key::Backspace,
        NamedKey::Delete => egui::Key::Delete,
        NamedKey::Insert => egui::Key::Insert,
        NamedKey::Escape => egui::Key::Escape,
        NamedKey::Copy => egui::Key::Copy,
        NamedKey::Cut => egui::Key::Cut,
        NamedKey::Paste => egui::Key::Paste,
        _ => return None,
    })
}

/// While this exists, macOS gives the keys to no other program. The system counts how often it was
/// asked, so each one has to be given back.
struct SecureInput;

#[cfg(target_os = "macos")]
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn EnableSecureEventInput() -> i32;
    fn DisableSecureEventInput() -> i32;
}

impl SecureInput {
    fn new() -> Self {
        // SAFETY: takes nothing, and may be called at any time on this thread.
        #[cfg(target_os = "macos")]
        unsafe {
            EnableSecureEventInput();
        }
        Self
    }
}

impl Drop for SecureInput {
    fn drop(&mut self) {
        // SAFETY: as above, once for each `new`.
        #[cfg(target_os = "macos")]
        unsafe {
            DisableSecureEventInput();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_only_counts_for_the_picture_it_was_asked_for() {
        let mut answers = Answers::default();
        answers.sent(None);
        // A question comes before the display has shown the last picture.
        answers.sent(Some(1));
        assert_eq!(answers.came(), None);
        answers.sent(Some(1));
        // Drawn once more, which changes nothing about the first one.
        answers.sent(Some(1));
        assert_eq!(answers.came(), Some(1));
        // Another question takes its place.
        answers.sent(Some(2));
        answers.sent(Some(3));
        assert_eq!(answers.came(), None);
        answers.sent(Some(3));
        assert_eq!(answers.came(), Some(3));
        assert_eq!(answers.came(), None);
    }
}
