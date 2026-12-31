//! The browser window: its tabs, the page in front, and what the person does with them.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::Write;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use constellation::connections::{self, Connection};
use euclid::{Point2D, Rect, Scale, Size2D};
use servo::{
    Cursor, DevicePoint, EventLoopWaker, InputEvent, LoadStatus, MouseButtonAction,
    MouseButtonEvent, MouseLeftViewportEvent, MouseMoveEvent, NavigationRequest,
    OffscreenRenderingContext, Opts, PermissionRequest, Preferences, RenderingContext, Servo,
    ServoBuilder, WebView, WebViewBuilder, WebViewDelegate, WheelEvent, WindowRenderingContext,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey, PhysicalKey};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::{Window, WindowId};

use crate::bar::{self, Bar, Order, Shown};
use crate::pace::{Pace, Timer};
use crate::shown_text::{self, Address};
use crate::tabs::{Tab, Tabs};
use crate::updates::Updates;
use crate::vault::Vault;
use crate::{input, lifetime, policy};

/// Sent to the window's event loop when Servo has work to do there, or the next picture is due.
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
    start_url: Option<Url>,
    waker: Waker,
    vault: &'static Vault,
    updates: Option<&'static Updates>,
    browser: Option<Rc<Browser>>,
}

/// The two parts of the window.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Bar,
    Page,
}

struct Browser {
    window: Rc<Window>,
    window_context: Rc<WindowRenderingContext>,
    /// All pages draw here, but only the one in front does. The window shows it below the bar.
    page_context: Rc<OffscreenRenderingContext>,
    pace: Rc<Pace>,
    waker: Waker,
    servo: Servo,
    vault: &'static Vault,
    updates: Option<&'static Updates>,
    bar: RefCell<Bar>,
    tabs: RefCell<Tabs<WebView>>,
    /// In pixels of the window.
    pointer: Cell<DevicePoint>,
    /// Where the pointer is. While a button is down, that's the part where it went down.
    part: Cell<Part>,
    buttons_down: Cell<u32>,
    modifiers: Cell<ModifiersState>,
    /// The title of the window, because not every system tells it.
    title: RefCell<String>,
    /// Whether nobody can see the window, as far as the system says so.
    is_hidden: Cell<bool>,
    /// Whether something has to be drawn although nobody can see it.
    has_hidden_frame: Cell<bool>,
    /// The keys that went down for the bar or for a shortcut. A page doesn't get to see how they
    /// repeat or come up again, even if it has the keyboard by then.
    keys: RefCell<HashSet<PhysicalKey>>,
    /// The keys that were already down when the window got the keyboard. On X11, their next repeat
    /// looks as if they went down again, and Enter would count as a choice.
    held: RefCell<HashSet<PhysicalKey>>,
    /// What the bar shows isn't up to date, or something in it moves.
    is_changed: Cell<bool>,
    /// Something moves in the bar, so its next picture is on its way.
    moves: Cell<bool>,
    /// The address of a page changed since Servo last read its messages.
    has_new_address: Cell<bool>,
    /// The person has closed the last tab.
    is_over: Cell<bool>,
}

impl App {
    /// Without `start_url`, the window opens with an empty tab.
    pub fn new(
        event_loop: &EventLoop<Wake>,
        start_url: Option<Url>,
        vault: &'static Vault,
        updates: Option<&'static Updates>,
    ) -> Self {
        Self {
            start_url,
            waker: Waker::new(event_loop.create_proxy()),
            vault,
            updates,
            browser: None,
        }
    }
}

impl Browser {
    fn open(
        event_loop: &ActiveEventLoop,
        waker: Waker,
        start_url: Option<Url>,
        vault: &'static Vault,
        updates: Option<&'static Updates>,
    ) -> Rc<Self> {
        let attributes = Window::default_attributes()
            .with_title("RustyBrowser")
            .with_min_inner_size(LogicalSize::new(400.0, 240.0));
        let window = event_loop
            .create_window(attributes)
            .expect("could not create the window");
        let window = Rc::new(window);
        let pace = Rc::new(Pace::of(window.clone()));
        let window_context = Rc::new(
            WindowRenderingContext::new_with_refresh_driver(
                event_loop.display_handle().expect("no display handle"),
                window.window_handle().expect("no window handle"),
                window.inner_size(),
                pace.clone(),
            )
            .expect("could not set up drawing for the window"),
        );
        let _ = window_context.make_current();
        let bar = Bar::new(window.clone(), &window_context).expect("could not set up the bar");
        let page_size = page_size(window.inner_size(), bar.height());
        let page_context = Rc::new(window_context.offscreen_context(page_size));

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
                dom_intersection_observer_enabled: true,
                ..Preferences::default()
            })
            .event_loop_waker(Box::new(waker.clone()))
            .build();
        if let Some(updates) = updates {
            updates.begin(Box::new(waker.clone()));
        }

        let browser = Rc::new(Self {
            window,
            window_context,
            page_context,
            pace,
            waker,
            servo,
            vault,
            updates,
            bar: RefCell::new(bar),
            tabs: RefCell::new(Tabs::new()),
            pointer: Cell::new(DevicePoint::zero()),
            part: Cell::new(Part::Page),
            buttons_down: Cell::new(0),
            modifiers: Cell::new(ModifiersState::empty()),
            title: RefCell::default(),
            is_hidden: Cell::new(false),
            has_hidden_frame: Cell::new(false),
            keys: RefCell::default(),
            held: RefCell::default(),
            is_changed: Cell::new(true),
            moves: Cell::new(false),
            has_new_address: Cell::new(false),
            is_over: Cell::new(false),
        });
        match start_url {
            Some(url) => browser.load(url),
            None => browser.show_front(),
        }
        browser
    }

    /// The page in front, unless the tab is empty.
    fn page(&self) -> Option<WebView> {
        self.tabs.borrow().front().page.clone()
    }

    /// Opens an address in the tab in front.
    fn load(self: &Rc<Self>, url: Url) {
        self.vault.person_opens(url.host_str());
        let page = self.page();
        if let Some(page) = &page {
            page.load(url.clone());
        }
        let is_new = page.is_none();
        let page = page.unwrap_or_else(|| {
            WebViewBuilder::new(&self.servo, self.page_context.clone())
                .url(url.clone())
                .hidpi_scale_factor(Scale::new(self.window.scale_factor() as f32))
                .delegate(self.clone())
                .build()
        });
        let mut tabs = self.tabs.borrow_mut();
        let tab = tabs.front_mut();
        tab.page = Some(page);
        tab.opened = Some(url);
        tab.is_waiting = true;
        drop(tabs);
        if is_new {
            self.show_front();
        }
    }

    /// Any page can draw what all of them have ready.
    fn any_page(&self) -> Option<WebView> {
        let tabs = self.tabs.borrow();
        tabs.iter().find_map(|tab| tab.page.clone())
    }

    /// Only the page in front moves, and only while somebody can see the window.
    fn show_pages(&self) {
        let front = self.page();
        for tab in self.tabs.borrow().iter() {
            let Some(page) = &tab.page else { continue };
            if front.as_ref() != Some(page) {
                page.hide();
                page.set_focused(false);
            } else if self.is_hidden.get() {
                page.hide();
            }
        }
        // Not before the others are hidden, because they all draw in the same place.
        if let Some(page) = front.filter(|_| !self.is_hidden.get()) {
            page.show();
        }
    }

    /// Brings everything in line with the tabs after another one came to the front.
    fn show_front(&self) {
        self.show_pages();
        let front = self.page();
        let mut bar = self.bar.borrow_mut();
        match &front {
            Some(page) => {
                bar.leave();
                self.show_cursor(page.cursor());
            }
            None => bar.edit(""),
        }
        drop(bar);
        self.follow_keyboard();
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// A page only has the focus while keys go to it.
    fn follow_keyboard(&self) {
        if let Some(page) = self.page() {
            page.set_focused(!self.bar.borrow().has_keyboard());
        }
    }

    fn carry_out(self: &Rc<Self>, order: Order) {
        let page = self.page();
        match (order, page) {
            (Order::Open(text), _) => match policy::destination(&text) {
                Some(url) => self.load(url),
                None => self.bar.borrow_mut().edit(&text),
            },
            (Order::NewTab, _) => {
                self.tabs.borrow_mut().open();
                self.show_front();
            }
            (Order::ShowTab(number), _) => self.go_to(|tabs| tabs.show(number)),
            (Order::CloseTab(number), _) => self.close(number),
            (Order::ShowVault, _) => self.vault.show_window(),
            (Order::Update, _) => self.update(),
            (Order::Reload, Some(page)) => page.reload(),
            (Order::Back, Some(page)) if page.can_go_back() => {
                page.go_back(1);
            }
            (Order::Forward, Some(page)) if page.can_go_forward() => {
                page.go_forward(1);
            }
            _ => {}
        }
        self.is_changed.set(true);
    }

    fn update(&self) {
        if let Some(updates) = self.updates {
            updates.start_again();
            self.is_over.set(true);
        }
    }

    fn go_to(&self, choose: impl FnOnce(&mut Tabs<WebView>)) {
        let mut tabs = self.tabs.borrow_mut();
        let last = tabs.front().number;
        choose(&mut tabs);
        let is_other = tabs.front().number != last;
        drop(tabs);
        if is_other {
            self.show_front();
        }
    }

    fn close(&self, number: u64) {
        let mut is_last = false;
        self.go_to(|tabs| is_last = !tabs.close(number));
        self.is_over.set(is_last);
    }

    /// Handles the browser's own shortcuts. Returns false for all other keys.
    fn handle_shortcut(self: &Rc<Self>, event: &KeyEvent) -> bool {
        let modifiers = self.modifiers.get();
        let (control, alt) = (modifiers.control_key(), modifiers.alt_key());
        // Control and Alt together write a letter on many keyboards.
        let command = if cfg!(target_os = "macos") {
            modifiers.super_key()
        } else {
            control && !alt
        };
        // These go from word to word on macOS.
        let moves_in_text = cfg!(target_os = "macos") && self.bar.borrow().has_keyboard();
        // Holding the keys down doesn't close one tab after the other.
        let is_first = !event.repeat;
        match &event.logical_key {
            Key::Named(NamedKey::F5) => self.carry_out(Order::Reload),
            Key::Named(NamedKey::F6) => self.edit_address(),
            Key::Named(NamedKey::ArrowLeft) if alt && !moves_in_text => self.carry_out(Order::Back),
            Key::Named(NamedKey::ArrowRight) if alt && !moves_in_text => {
                self.carry_out(Order::Forward)
            }
            Key::Named(NamedKey::Tab) if control && !alt => {
                let by = if modifiers.shift_key() { -1 } else { 1 };
                self.go_to(|tabs| tabs.step(by));
            }
            Key::Character(text) if command => match &*text.to_lowercase() {
                "r" => self.carry_out(Order::Reload),
                "l" if !modifiers.shift_key() => self.edit_address(),
                "l" if is_first => self.carry_out(Order::ShowVault),
                "t" if is_first => self.carry_out(Order::NewTab),
                "w" if is_first => {
                    let number = self.tabs.borrow().front().number;
                    self.close(number);
                }
                "l" | "t" | "w" => {}
                // The last one always is the last tab.
                "9" => self.go_to(|tabs| tabs.show_place(usize::MAX)),
                digit @ ("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8") => {
                    let place = usize::from(digit.as_bytes()[0] - b'1');
                    self.go_to(|tabs| tabs.show_place(place));
                }
                _ => return false,
            },
            _ => return false,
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

    fn edit_address(&self) {
        let address = address(self.tabs.borrow().front());
        let text = shown_text::to_edit(address.as_ref());
        self.bar.borrow_mut().edit(&text);
    }

    fn hear_key(self: &Rc<Self>, whole: &WindowEvent, event: &KeyEvent) {
        let key = event.physical_key;
        // For pages, a key in `held` only repeats. It may really be new, because winit only asks what is
        // down a moment after the window got the keyboard, so shortcuts don't ignore it.
        let was_held = self.held.borrow_mut().remove(&key);
        let mut marked = event.clone();
        marked.repeat |= was_held && event.state == ElementState::Pressed;
        if event.state == ElementState::Released {
            if self.keys.borrow_mut().remove(&key) {
                return self.hear_bar(whole);
            }
        } else {
            let is_shortcut = self.handle_shortcut(event);
            let mut bar = self.bar.borrow_mut();
            if !is_shortcut && self.page().is_none() && !bar.has_keyboard() {
                bar.edit("");
            }
            let has_bar = bar.has_keyboard();
            drop(bar);
            if !marked.repeat {
                self.keys.borrow_mut().remove(&key);
            }
            if is_shortcut || has_bar {
                self.keys.borrow_mut().insert(key);
            }
            if is_shortcut {
                return self.update_bar();
            }
            if has_bar {
                return self.hear_bar(whole);
            }
            // It went down for the bar, and has been held down since then.
            if self.keys.borrow().contains(&key) {
                return;
            }
        }
        if let Some(page) = self.page() {
            let event = input::keyboard_event(&marked, self.modifiers.get());
            page.notify_input_event(InputEvent::Keyboard(event));
        }
    }

    /// Passes an event on to the bar, and does at once what comes of it, so that the next key already
    /// goes to the right part.
    fn hear_bar(self: &Rc<Self>, event: &WindowEvent) {
        self.bar.borrow_mut().hear(event);
        self.update_bar();
    }

    fn update_bar(self: &Rc<Self>) {
        self.is_changed.set(false);
        let shown = self.shown();
        let (orders, moves) = self.bar.borrow_mut().update(&shown);
        for order in orders {
            self.carry_out(order);
        }
        self.follow_keyboard();
        if moves && !self.moves.replace(true) {
            let waker = self.waker.clone();
            self.pace.observe(Box::new(move || waker.wake()));
        }
        self.draw_soon();
    }

    fn shown(&self) -> Shown {
        let tabs = self.tabs.borrow();
        let front = tabs.front();
        let page = front.page.as_ref();
        Shown {
            tabs: tabs.iter().map(shown_tab).collect(),
            front: front.number,
            address: address(front),
            connection: connection(front),
            can_go_back: page.is_some_and(WebView::can_go_back),
            can_go_forward: page.is_some_and(WebView::can_go_forward),
            has_vault: self.vault.is_there(),
            has_update: self.updates.is_some_and(Updates::is_ready),
        }
    }

    /// Moves the pointer, and tells the part that it has left.
    fn move_pointer(self: &Rc<Self>, whole: &WindowEvent, to: DevicePoint) {
        self.pointer.set(to);
        let last = self.part.get();
        if self.buttons_down.get() == 0 {
            self.part.set(self.part_under_pointer());
        }
        let part = self.part.get();
        let page = self.page();
        match part {
            Part::Bar => {
                if let Some(page) = page.filter(|_| last != part) {
                    let event = MouseLeftViewportEvent::default();
                    page.notify_input_event(InputEvent::MouseLeftViewport(event));
                }
                self.hear_bar(whole);
            }
            Part::Page => {
                if last != part
                    && let WindowEvent::CursorMoved { device_id, .. } = *whole
                {
                    self.hear_bar(&WindowEvent::CursorLeft { device_id });
                    self.show_cursor(page.as_ref().map_or(Cursor::Default, WebView::cursor));
                }
                if let Some(page) = page {
                    let event = MouseMoveEvent::new(self.point_in_page().into());
                    page.notify_input_event(InputEvent::MouseMove(event));
                }
            }
        }
    }

    fn part_under_pointer(&self) -> Part {
        if self.pointer.get().y < self.bar.borrow().end() as f32 {
            Part::Bar
        } else {
            Part::Page
        }
    }

    fn point_in_page(&self) -> DevicePoint {
        let point = self.pointer.get();
        DevicePoint::new(point.x, point.y - self.bar.borrow().height() as f32)
    }

    fn show_cursor(&self, cursor: Cursor) {
        if self.part.get() == Part::Page {
            self.window.set_cursor_visible(cursor != Cursor::None);
            self.window.set_cursor(input::cursor_icon(cursor));
        }
    }

    fn resize(&self) {
        let size = self.window.inner_size();
        let (width, height) = (size.width.max(1), size.height.max(1));
        self.window_context.resize(PhysicalSize::new(width, height));
        let size = page_size(size, self.bar.borrow().height());
        // One of them changes the size for all.
        match self.any_page() {
            Some(page) => page.resize(size),
            None => {
                let _ = self.window_context.make_current();
                self.page_context.resize(size);
            }
        }
        self.is_changed.set(true);
        self.draw_soon();
    }

    fn draw(self: &Rc<Self>) {
        if self.is_changed.get() {
            self.update_bar();
        }
        if let Some(page) = self.any_page() {
            page.paint();
        }
        let copy = (self.page()).and_then(|_| self.page_context.render_to_parent_callback());
        let window = &self.window_context;
        let _ = window.make_current();
        window.prepare_for_rendering();
        let size = window.size();
        let mut bar = self.bar.borrow_mut();
        let is_empty = copy.is_none();
        if let Some(copy) = copy {
            // OpenGL counts rows from the bottom.
            let height = size.height.saturating_sub(bar.height());
            let below = Size2D::new(size.width, height).to_i32();
            copy(&window.glow_gl_api(), Rect::new(Point2D::zero(), below));
        }
        // After the page, because a part of it can be over the page.
        bar.draw(size, is_empty);
        window.present();
    }

    /// Lets Servo handle everything that waits, and shows the result.
    fn spin_event_loop(&self) {
        self.servo.spin_event_loop();
        // Servo reads what there is to draw first, and hears of a new address right after the new
        // page. So the page may only be there now. The old one is never drawn after that.
        if self.has_new_address.take() {
            self.servo.spin_event_loop();
        }
        if self.updates.is_some_and(Updates::has_news) {
            self.is_changed.set(true);
            // A test can't press the button on every system.
            #[cfg(feature = "test-updates")]
            self.update();
        }
        if self.pace.is_due() {
            if self.moves.take() {
                self.is_changed.set(true);
            }
            self.draw_soon();
        }
        // The system may not ask for a drawing of a hidden window, and each one that Servo keeps
        // needs memory.
        if self.has_hidden_frame.take()
            && let Some(page) = self.any_page()
        {
            page.paint();
        }
        // The title and the address come in separate messages. Only after all of them do they
        // surely belong to the same page.
        if self.is_changed.get() {
            let page = self.page();
            let title = page.as_ref().and_then(WebView::page_title);
            let url = page.and_then(|page| page.url());
            let title = shown_text::window_title(url.as_ref(), title.as_deref());
            if *self.title.borrow() != title {
                self.window.set_title(&title);
                self.title.replace(title);
            }
            self.draw_soon();
        }
    }
}

/// The room below the bar, but at least one pixel.
fn page_size(window: PhysicalSize<u32>, bar: u32) -> PhysicalSize<u32> {
    let height = window.height.saturating_sub(bar);
    PhysicalSize::new(window.width.max(1), height.max(1))
}

/// Whose page is in a tab. Before the first page has come, nothing of any page can be seen, so it's
/// where the person wants to go. After that, it only changes together with the page.
fn address(tab: &Tab<WebView>) -> Option<Url> {
    let page = tab.page.as_ref()?;
    page.url().or_else(|| tab.opened.clone())
}

/// How the page in a tab was encrypted. The engine can already know of the next page, so this has to
/// be about the site that the address says.
fn connection(tab: &Tab<WebView>) -> Option<Connection> {
    let page = tab.page.as_ref()?;
    let shown = page.url().filter(|url| url.scheme() == "https")?;
    let (answered, connection) = connections::of(page.id())?;
    (answered.as_url().origin() == shown.origin()).then_some(connection)
}

fn shown_tab(tab: &Tab<WebView>) -> bar::Tab {
    let title = tab.page.as_ref().and_then(WebView::page_title);
    let title = shown_text::clean(&title.unwrap_or_default(), 100);
    let name = match address(tab) {
        _ if !title.is_empty() => title,
        Some(url) => Address::of(&url).site,
        None => "New tab".into(),
    };
    let is_done = |page: &WebView| {
        matches!(
            page.load_status(),
            LoadStatus::Complete | LoadStatus::Stopped
        )
    };
    bar::Tab {
        number: tab.number,
        name,
        is_loading: tab.is_waiting || tab.page.as_ref().is_some_and(|page| !is_done(page)),
    }
}

impl WebViewDelegate for Browser {
    fn notify_new_frame_ready(&self, _: WebView) {
        self.draw_soon();
    }

    /// This also comes if an address had nothing to show, such as a file to download.
    fn notify_url_changed(&self, page: WebView, _: Url) {
        if let Some(tab) = self.tabs.borrow_mut().of(&page) {
            tab.is_waiting = false;
        }
        self.has_new_address.set(true);
        self.is_changed.set(true);
    }

    fn notify_load_status_changed(&self, page: WebView, status: LoadStatus) {
        // The page before can still finish while the tab waits for the next one.
        if status == LoadStatus::Started
            && let Some(tab) = self.tabs.borrow_mut().of(&page)
        {
            tab.is_waiting = false;
        }
        self.is_changed.set(true);
    }

    fn notify_history_changed(&self, _: WebView, _: Vec<Url>, _: usize) {
        self.is_changed.set(true);
    }

    fn notify_page_title_changed(&self, _: WebView, _: Option<String>) {
        self.is_changed.set(true);
    }

    fn notify_cursor_changed(&self, page: WebView, cursor: Cursor) {
        if self.page() == Some(page) {
            self.show_cursor(cursor);
        }
    }

    /// The page closed itself. The tab stays, or the page could choose when the keys go to another.
    fn notify_closed(&self, page: WebView) {
        let is_front = self.page().as_ref() == Some(&page);
        if let Some(tab) = self.tabs.borrow_mut().of(&page) {
            tab.empty();
        }
        if is_front {
            self.show_front();
        }
        self.is_changed.set(true);
    }

    /// Servo shows a crash page in the place of the page, or of the frame if only that crashed.
    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        // The reason can come from the page.
        log(&format!(
            "A page crashed: {}",
            shown_text::clean(&reason, 1000)
        ));
    }

    fn request_navigation(&self, page: WebView, request: NavigationRequest) {
        let opened = (self.tabs.borrow_mut().of(&page)).and_then(|tab| tab.opened.clone());
        // A file that is shown can be loaded again, also after the person was somewhere else.
        let is_same = page.url().as_ref() == Some(&request.url);
        if is_same || policy::page_may_navigate_to(&request.url, opened.as_ref()) {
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
                self.updates,
            ));
        }
    }

    /// Comes when the window has closed, and when macOS ends the browser from its menu, which never
    /// returns to `main`.
    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.vault.close();
        let (vault, updates) = (self.vault, self.updates);
        let finish = move || {
            vault.finish();
            if let Some(updates) = updates {
                updates.finish();
            }
        };
        lifetime::exit_within(Duration::from_secs(2), finish);
        if let Some(updates) = updates {
            updates.works();
        }
        if let Some(browser) = self.browser.take() {
            // The pages and the browser refer to each other, so release the pages first. Otherwise
            // Servo never gets to shut down.
            drop(browser.tabs.replace(Tabs::new()));
        }
        // Servo has shut down now, so no more cookies come.
        finish();
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: Wake) {
        if let Some(browser) = &self.browser {
            self.waker.run(|| browser.spin_event_loop());
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(browser) = &self.browser else { return };

        if let Some(is_hidden) = hides(&event)
            && browser.is_hidden.replace(is_hidden) != is_hidden
        {
            browser.show_pages();
            browser.draw_soon();
        }
        match &event {
            WindowEvent::CloseRequested => browser.is_over.set(true),
            WindowEvent::RedrawRequested => browser.draw(),
            WindowEvent::Resized(_) => browser.resize(),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let scale = Scale::new(*scale_factor as f32);
                for tab in browser.tabs.borrow().iter() {
                    if let Some(page) = &tab.page {
                        page.set_hidpi_scale_factor(scale);
                    }
                }
                browser.bar.borrow_mut().hear(&event);
                browser.resize();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                browser.modifiers.set(modifiers.state());
                browser.bar.borrow_mut().hear(&event);
            }
            WindowEvent::KeyboardInput {
                event: key,
                is_synthetic: true,
                ..
            } if key.state == ElementState::Pressed => {
                // Windows tells which keys repeat, and gives both Enter keys the same name here.
                if !cfg!(windows) {
                    browser.held.borrow_mut().insert(key.physical_key);
                }
            }
            WindowEvent::KeyboardInput { event: key, .. } => browser.hear_key(&event, key),
            WindowEvent::CursorMoved { position, .. } => {
                let to = DevicePoint::new(position.x as f32, position.y as f32);
                browser.move_pointer(&event, to);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let down = browser.buttons_down.get();
                let action = match state {
                    ElementState::Pressed => {
                        // The bar may have come or gone under a pointer that stands still.
                        if down == 0 {
                            browser.part.set(browser.part_under_pointer());
                        }
                        browser.buttons_down.set(down + 1);
                        MouseButtonAction::Down
                    }
                    ElementState::Released => {
                        browser.buttons_down.set(down.saturating_sub(1));
                        MouseButtonAction::Up
                    }
                };
                if browser.part.get() == Part::Bar {
                    browser.hear_bar(&event);
                } else if let Some(page) = browser.page() {
                    if action == MouseButtonAction::Down {
                        browser.bar.borrow_mut().leave();
                        browser.update_bar();
                    }
                    page.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                        action,
                        input::mouse_button(*button),
                        browser.point_in_page().into(),
                    )));
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if browser.part.get() == Part::Bar {
                    browser.hear_bar(&event);
                } else if let Some(page) = browser.page() {
                    page.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                        input::wheel_delta(*delta),
                        browser.point_in_page().into(),
                        input::modifiers(browser.modifiers.get()),
                    )));
                }
            }
            // The window may never hear that a button or a key came up.
            WindowEvent::Focused(false) => {
                browser.buttons_down.set(0);
                browser.held.borrow_mut().clear();
                browser.hear_bar(&event);
            }
            WindowEvent::CursorLeft { .. }
            | WindowEvent::Focused(_)
            | WindowEvent::Ime(_)
            | WindowEvent::ThemeChanged(_) => browser.hear_bar(&event),
            _ => {}
        }
        if browser.is_over.get() {
            event_loop.exit();
            return;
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
