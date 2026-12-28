//! The browser window and the web page inside it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use euclid::Scale;
use servo::{
    Cursor, DevicePoint, EventLoopWaker, InputEvent, LoadStatus, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, NavigationRequest, Opts, PermissionRequest, Preferences,
    RenderingContext, Servo, ServoBuilder, WebView, WebViewBuilder, WebViewDelegate, WheelEvent,
    WindowRenderingContext,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::{Window, WindowId};

use crate::{input, lifetime, policy};

/// Sent to the window's event loop when Servo has work to do there.
#[derive(Debug)]
pub struct Wake;

#[derive(Clone)]
struct Waker(EventLoopProxy<Wake>);

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        // This fails only when the event loop has already ended.
        let _ = self.0.send_event(Wake);
    }
}

pub struct App {
    start_url: Url,
    waker: Waker,
    browser: Option<Rc<Browser>>,
}

struct Browser {
    window: Window,
    rendering_context: Rc<WindowRenderingContext>,
    servo: Servo,
    webview: RefCell<Option<WebView>>,
    start_url: Url,
    pointer: Cell<DevicePoint>,
    modifiers: Cell<ModifiersState>,
}

impl App {
    pub fn new(event_loop: &EventLoop<Wake>, start_url: Url) -> Self {
        Self {
            start_url,
            waker: Waker(event_loop.create_proxy()),
            browser: None,
        }
    }
}

impl Browser {
    fn open(event_loop: &ActiveEventLoop, waker: Waker, start_url: Url) -> Rc<Self> {
        let window = event_loop
            .create_window(Window::default_attributes().with_title("RustyBrowser"))
            .expect("could not create the window");
        let rendering_context = Rc::new(
            WindowRenderingContext::new(
                event_loop.display_handle().expect("no display handle"),
                window.window_handle().expect("no window handle"),
                window.inner_size(),
            )
            .expect("could not set up drawing for the window"),
        );
        let _ = rendering_context.make_current();

        let servo = ServoBuilder::default()
            .opts(Opts {
                // Run web content outside the process that owns the window and the network.
                multiprocess: true,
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
        servo.setup_logging();

        let browser = Rc::new(Self {
            window,
            rendering_context,
            servo,
            webview: RefCell::new(None),
            start_url: start_url.clone(),
            pointer: Cell::new(DevicePoint::zero()),
            modifiers: Cell::new(ModifiersState::empty()),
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
        let back = modifiers.alt_key() && event.logical_key == Key::Named(NamedKey::ArrowLeft);
        let forward = modifiers.alt_key() && event.logical_key == Key::Named(NamedKey::ArrowRight);
        if !(reload || back || forward) {
            return false;
        }
        if event.state == ElementState::Pressed {
            if reload {
                webview.reload();
            } else if back && webview.can_go_back() {
                webview.go_back(1);
            } else if forward && webview.can_go_forward() {
                webview.go_forward(1);
            }
        }
        true
    }

    /// The title always includes the site, since there is no address bar yet.
    fn update_title(&self, webview: &WebView) {
        let site = match webview.url() {
            Some(url) if url.has_host() => url.origin().ascii_serialization(),
            Some(url) => url.scheme().to_owned(),
            None => String::new(),
        };
        let title = webview.page_title().unwrap_or_default();
        self.window
            .set_title(&format!("[{site}] {title} - RustyBrowser"));
    }
}

impl WebViewDelegate for Browser {
    fn notify_new_frame_ready(&self, _: WebView) {
        self.window.request_redraw();
    }

    fn notify_url_changed(&self, webview: WebView, _: Url) {
        self.update_title(&webview);
    }

    fn notify_page_title_changed(&self, webview: WebView, _: Option<String>) {
        self.update_title(&webview);
    }

    fn notify_load_status_changed(&self, webview: WebView, _: LoadStatus) {
        self.update_title(&webview);
    }

    fn notify_cursor_changed(&self, _: WebView, cursor: Cursor) {
        self.window.set_cursor_visible(cursor != Cursor::None);
        self.window.set_cursor(input::cursor_icon(cursor));
    }

    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        eprintln!("The page crashed: {reason}");
        self.window.set_title("Page crashed - RustyBrowser");
    }

    fn request_navigation(&self, _: WebView, request: NavigationRequest) {
        if policy::page_may_navigate_to(&request.url, &self.start_url) {
            request.allow();
        } else {
            eprintln!("Blocked navigation to {}", request.url);
            request.deny();
        }
    }

    /// There is no permission prompt yet, so every request is refused.
    fn request_permission(&self, _: WebView, request: PermissionRequest) {
        request.deny();
    }
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.browser.is_none() {
            self.browser = Some(Browser::open(
                event_loop,
                self.waker.clone(),
                self.start_url.clone(),
            ));
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: Wake) {
        if let Some(browser) = &self.browser {
            browser.servo.spin_event_loop();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(browser) = &self.browser else { return };
        let Some(webview) = browser.webview() else {
            return;
        };

        match event {
            WindowEvent::CloseRequested => {
                // The page and the browser refer to each other, so release the page first.
                // Otherwise Servo never gets to shut down.
                browser.webview.take();
                event_loop.exit();
                lifetime::exit_within(Duration::from_secs(2));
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
        browser.servo.spin_event_loop();
    }
}
