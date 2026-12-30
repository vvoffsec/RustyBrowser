//! The browser window and the web page inside it.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use euclid::Scale;
use servo::{
    Cursor, DevicePoint, EventLoopWaker, InputEvent, MouseButtonAction, MouseButtonEvent,
    MouseMoveEvent, NavigationRequest, Opts, PermissionRequest, Preferences, RenderingContext,
    Servo, ServoBuilder, WebView, WebViewBuilder, WebViewDelegate, WheelEvent,
    WindowRenderingContext,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::{Window, WindowId};

use crate::pace::{Pace, Timer};
use crate::vault::Vault;
use crate::{input, lifetime, policy, shown_text};

/// Sent to the window's event loop when Servo has work to do there.
#[derive(Debug)]
pub struct Wake;

/// The longest time that is left for other things between two turns of Servo.
const LONGEST_PAUSE: Duration = Duration::from_millis(5);

/// Lets Servo work in the window's event loop. The loop doesn't draw or look at the keyboard while
/// there is another [`Wake`], and busy pages always have more work. So there is only one at a time,
/// and a pause after it if more work has come meanwhile, as long as the turn itself was.
#[derive(Clone)]
struct Waker {
    state: Arc<Mutex<State>>,
    timer: Timer,
}

struct State {
    /// Never copied, because macOS keeps each copy until the browser ends.
    window: EventLoopProxy<Wake>,
    turn: Turn,
}

enum Turn {
    Idle,
    Asked,
    Running,
    /// More work came during this one.
    AskedAgain,
}

impl State {
    fn ask(&mut self) {
        // This fails only when the event loop has already ended.
        let _ = self.window.send_event(Wake);
        self.turn = Turn::Asked;
    }
}

impl Waker {
    fn new(window: EventLoopProxy<Wake>) -> Self {
        let turn = Turn::Idle;
        Self {
            state: Arc::new(Mutex::new(State { window, turn })),
            timer: Timer::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, work: impl FnOnce()) {
        self.state().turn = Turn::Running;
        let start = Instant::now();
        work();
        let end = Instant::now();
        let mut state = self.state();
        if matches!(state.turn, Turn::AskedAgain) {
            let pause = (end - start).min(LONGEST_PAUSE);
            let waker = self.clone();
            self.timer
                .add(end + pause, Box::new(move || waker.state().ask()));
        } else {
            state.turn = Turn::Idle;
        }
    }
}

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        let mut state = self.state();
        match state.turn {
            Turn::Idle => state.ask(),
            Turn::Running => state.turn = Turn::AskedAgain,
            Turn::Asked | Turn::AskedAgain => {}
        }
    }
}

pub struct App {
    start_url: Url,
    waker: Waker,
    vault: &'static Vault,
    browser: Option<Rc<Browser>>,
}

struct Browser {
    window: Rc<Window>,
    rendering_context: Rc<WindowRenderingContext>,
    pace: Rc<Pace>,
    servo: Servo,
    webview: RefCell<Option<WebView>>,
    vault: &'static Vault,
    start_url: Url,
    pointer: Cell<DevicePoint>,
    modifiers: Cell<ModifiersState>,
    /// Whether the page's address or title changed since the window's title was set.
    title_changed: Cell<bool>,
    /// Whether nobody can see the window, as far as the system says so.
    is_hidden: Cell<bool>,
    /// Whether something has to be drawn although nobody can see it.
    has_hidden_frame: Cell<bool>,
}

impl App {
    pub fn new(event_loop: &EventLoop<Wake>, start_url: Url, vault: &'static Vault) -> Self {
        Self {
            start_url,
            waker: Waker::new(event_loop.create_proxy()),
            vault,
            browser: None,
        }
    }
}

impl Browser {
    fn open(
        event_loop: &ActiveEventLoop,
        waker: Waker,
        start_url: Url,
        vault: &'static Vault,
    ) -> Rc<Self> {
        let window = event_loop
            .create_window(Window::default_attributes().with_title("RustyBrowser"))
            .expect("could not create the window");
        let window = Rc::new(window);
        let pace = Rc::new(Pace::of(window.clone()));
        let rendering_context = Rc::new(
            WindowRenderingContext::new_with_refresh_driver(
                event_loop.display_handle().expect("no display handle"),
                window.window_handle().expect("no window handle"),
                window.inner_size(),
                pace.clone(),
            )
            .expect("could not set up drawing for the window"),
        );
        let _ = rendering_context.make_current();

        let servo = ServoBuilder::default()
            .opts(Opts {
                // Run web content outside the process that owns the window and the network.
                multiprocess: true,
                // Otherwise a page that panics takes the whole browser down.
                hard_fail: false,
                // Keep cookies and site data only until the browser closes.
                temporary_storage: true,
                ..Opts::default()
            })
            .preferences(Preferences {
                // Keep the web cache in memory. With temporary storage, Servo 0.9.0 leaves this
                // empty setting's cache behind as `cache.sqlite3` in the shared temporary folder.
                // Any other value turns the cache file off, but only with temporary storage.
                network_http_disk_cache: "off".into(),
                ..Preferences::default()
            })
            .event_loop_waker(Box::new(waker))
            .build();

        let browser = Rc::new(Self {
            window,
            rendering_context,
            pace,
            servo,
            webview: RefCell::new(None),
            vault,
            start_url: start_url.clone(),
            pointer: Cell::new(DevicePoint::zero()),
            modifiers: Cell::new(ModifiersState::empty()),
            title_changed: Cell::new(false),
            is_hidden: Cell::new(false),
            has_hidden_frame: Cell::new(false),
        });
        let webview = WebViewBuilder::new(&browser.servo, browser.rendering_context.clone())
            .url(start_url)
            .hidpi_scale_factor(Scale::new(browser.window.scale_factor() as f32))
            .delegate(browser.clone())
            .build();
        webview.show();
        webview.set_focused(true);
        *browser.webview.borrow_mut() = Some(webview);
        browser
    }

    fn webview(&self) -> Option<WebView> {
        self.webview.borrow().clone()
    }

    /// Handles the browser's own shortcuts. Returns false for keys that belong to the page.
    fn handle_shortcut(&self, webview: &WebView, event: &KeyEvent) -> bool {
        let modifiers = self.modifiers.get();
        let command = if cfg!(target_os = "macos") {
            modifiers.super_key()
        } else {
            modifiers.control_key()
        };
        let reload = match &event.logical_key {
            Key::Named(NamedKey::F5) => true,
            Key::Character(text) => command && text.eq_ignore_ascii_case("r"),
            _ => false,
        };
        let show_vault = command
            && modifiers.shift_key()
            && matches!(&event.logical_key, Key::Character(text) if text.eq_ignore_ascii_case("l"));
        let back = modifiers.alt_key() && event.logical_key == Key::Named(NamedKey::ArrowLeft);
        let forward = modifiers.alt_key() && event.logical_key == Key::Named(NamedKey::ArrowRight);
        if !(reload || back || forward || show_vault) {
            return false;
        }
        if event.state == ElementState::Pressed {
            if reload {
                webview.reload();
            } else if back && webview.can_go_back() {
                webview.go_back(1);
            } else if forward && webview.can_go_forward() {
                webview.go_forward(1);
            } else if show_vault && !event.repeat {
                self.vault.show_window();
            }
        }
        true
    }

    fn draw_soon(&self) {
        if self.is_hidden.get() {
            self.has_hidden_frame.set(true);
        } else {
            self.window.request_redraw();
        }
    }

    /// Lets Servo handle everything that waits, and shows the result.
    fn spin_event_loop(&self) {
        self.servo.spin_event_loop();
        if self.pace.is_due() {
            self.draw_soon();
        }
        // The system may not ask for a drawing of a hidden window, and each one that Servo keeps
        // needs memory.
        if self.has_hidden_frame.take()
            && let Some(webview) = self.webview()
        {
            webview.paint();
        }
        // The title and the address come in separate messages. Only after all of them do they
        // surely belong to the same page.
        if self.title_changed.take()
            && let Some(webview) = self.webview()
        {
            let title = webview.page_title();
            let title = shown_text::window_title(webview.url().as_ref(), title.as_deref());
            self.window.set_title(&title);
        }
    }
}

impl WebViewDelegate for Browser {
    fn notify_new_frame_ready(&self, _: WebView) {
        self.draw_soon();
    }

    fn notify_url_changed(&self, _: WebView, _: Url) {
        self.title_changed.set(true);
    }

    fn notify_page_title_changed(&self, _: WebView, _: Option<String>) {
        self.title_changed.set(true);
    }

    fn notify_cursor_changed(&self, _: WebView, cursor: Cursor) {
        self.window.set_cursor_visible(cursor != Cursor::None);
        self.window.set_cursor(input::cursor_icon(cursor));
    }

    /// Servo shows a crash page in the place of the page, or of the frame if only that crashed.
    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        // The reason can come from the page.
        log(&format!(
            "A page crashed: {}",
            shown_text::clean(&reason, 1000)
        ));
    }

    fn request_navigation(&self, _: WebView, request: NavigationRequest) {
        if policy::page_may_navigate_to(&request.url, &self.start_url) {
            request.allow();
        } else {
            let address = shown_text::clean(request.url.as_str(), 1000);
            log(&format!("Blocked navigation to {address}"));
            request.deny();
        }
    }

    /// There is no permission prompt yet, so every request is refused.
    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        request.deny();
    }
}

fn hides(event: &WindowEvent) -> Option<bool> {
    match event {
        WindowEvent::Occluded(is_hidden) => Some(*is_hidden),
        // Windows doesn't say that, and only makes a minimized window this small.
        WindowEvent::Resized(size) if cfg!(windows) => Some(size.width == 0 || size.height == 0),
        _ => None,
    }
}

/// `eprintln!` would end the browser if nobody reads its log any more.
pub fn log(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.browser.is_none() {
            self.browser = Some(Browser::open(
                event_loop,
                self.waker.clone(),
                self.start_url.clone(),
                self.vault,
            ));
        }
    }

    /// Comes when the window has closed, and when macOS ends the browser from its menu, which never
    /// returns to `main`.
    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.vault.close();
        lifetime::exit_within(Duration::from_secs(2), self.vault);
        if let Some(browser) = self.browser.take() {
            // The page and the browser refer to each other, so release the page first. Otherwise
            // Servo never gets to shut down.
            browser.webview.take();
        }
        // Servo has shut down now, so no more cookies come.
        self.vault.finish();
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: Wake) {
        if let Some(browser) = &self.browser {
            self.waker.run(|| browser.spin_event_loop());
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(browser) = &self.browser else { return };
        let Some(webview) = browser.webview() else {
            return;
        };

        if let Some(is_hidden) = hides(&event)
            && browser.is_hidden.replace(is_hidden) != is_hidden
        {
            // Nothing moves in a hidden page.
            if is_hidden {
                webview.hide();
            } else {
                webview.show();
            }
        }
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
                return;
            }
            WindowEvent::RedrawRequested => {
                webview.paint();
                browser.rendering_context.present();
            }
            WindowEvent::Resized(size) => webview.resize(size),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                webview.set_hidpi_scale_factor(Scale::new(scale_factor as f32));
            }
            WindowEvent::ModifiersChanged(modifiers) => browser.modifiers.set(modifiers.state()),
            WindowEvent::KeyboardInput { event, .. } => {
                if !browser.handle_shortcut(&webview, &event) {
                    let event = input::keyboard_event(&event, browser.modifiers.get());
                    webview.notify_input_event(InputEvent::Keyboard(event));
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let point = DevicePoint::new(position.x as f32, position.y as f32);
                browser.pointer.set(point);
                webview
                    .notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point.into())));
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let action = match state {
                    ElementState::Pressed => MouseButtonAction::Down,
                    ElementState::Released => MouseButtonAction::Up,
                };
                webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                    action,
                    input::mouse_button(button),
                    browser.pointer.get().into(),
                )));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                    input::wheel_delta(delta),
                    browser.pointer.get().into(),
                    input::modifiers(browser.modifiers.get()),
                )));
            }
            _ => {}
        }
        self.waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use winit::dpi::PhysicalSize;

    use super::*;

    #[test]
    fn a_covered_window_stays_hidden_when_its_size_changes() {
        let resized =
            |width, height| hides(&WindowEvent::Resized(PhysicalSize::new(width, height)));
        assert_eq!(hides(&WindowEvent::Occluded(true)), Some(true));
        assert_eq!(hides(&WindowEvent::Occluded(false)), Some(false));
        let on_windows = |is_hidden| cfg!(windows).then_some(is_hidden);
        assert_eq!(resized(800, 600), on_windows(false));
        assert_eq!(resized(0, 0), on_windows(true));
        assert_eq!(hides(&WindowEvent::Focused(false)), None);
    }
}
