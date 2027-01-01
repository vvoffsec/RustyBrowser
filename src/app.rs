//! The browser window: its tabs, the page in front, and what the person does with them.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};

use constellation::FAILED;
use constellation::captures;
use constellation::connections::{self, Connection};
use constellation::dates;
use constellation::downloads::{End, NewFile, Part as FilePart};
use constellation::icons;
use constellation::logins::{Field as LoginField, field_in, fill};
use constellation::permissions::{self, Asked};
use constellation::questions::{self, Asker, Print};
use constellation::{sounds, spelling};
use euclid::{Point2D, Rect, Scale, Size2D};
use http::HeaderValue;
use net::sign_ins;
use net_traits::pub_domains::registered_domain_name;
use servo::{
    AuthenticationRequest, CreateNewWebViewRequest, Cursor, DeviceIntRect, DevicePoint,
    EmbedderControl, EmbedderControlId, EventLoopWaker, FilePicker, InputEvent, InputEventId,
    InputEventResult, JSValue, LoadStatus, MouseButton, MouseButtonAction, MouseButtonEvent,
    MouseLeftViewportEvent, MouseMoveEvent, NavigationRequest, OffscreenRenderingContext, Opts,
    PermissionRequest, Preferences, RenderingContext, Servo, ServoBuilder, SiteData, StorageType,
    Theme, UrlRequest, WebView, WebViewBuilder, WebViewDelegate, WebViewId, WheelEvent,
    WindowRenderingContext,
};
use servo_constellation_traits::finding::{Find, Found, Step};
use servo_constellation_traits::{Permission, SAVE_ALL};
use url::Url;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey, PhysicalKey};
use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use winit::window::{Fullscreen, Window, WindowId};

use crate::asks::{self, Ask, Closing, Then};
use crate::bar::{self, Bar, Capture, GROUP_COLORS, Mark, Order, Shown, Sound};
use crate::blocking::{self, BLOCKING};
use crate::clipboard::SystemClipboard;
use crate::dangers::DANGERS;
use crate::default_browser;
use crate::door::{Door, Visit};
use crate::downloads::{self, Download, Downloads, State as FileState};
use crate::drag::{self, Drag};
use crate::folders::Sorted;
use crate::frame::{self, Frame};
use crate::import;
use crate::input::{self, Composer};
use crate::logins::{self, Logins};
use crate::memory::{Closed, Grouped, Memory, Session};
use crate::notes::{News, Notes};
use crate::over::{
    self, Answer, Bookmark, Choices, Collection, Deed, NameForm, Named, Note, Over, Places, Row,
    Spot, What, Wish,
};
use crate::pace::{Pace, Timer};
use crate::passkeys::Passkeys;
use crate::places::{self, Cause, Place, now};
use crate::position::{self, Finder};
use crate::printing::{self, Document, Job, Writing};
use crate::private;
#[cfg(target_os = "macos")]
use crate::quitting;
use crate::settings::{Search, Settings};
use crate::shown_text::{self, Address};
use crate::start::{self, StartPage};
use crate::tabs::{Files, Group, Tab, Tabs, Verdict};
use crate::updates::Updates;
use crate::vault::Vault;
use crate::{lifetime, policy};

/// Sent to the window's event loop when Servo has work to do there, or the next picture is due.
#[derive(Debug)]
pub struct Wake;

/// The person holds files over the window, but not over this page any more.
const LEAVE: &str = "document.servoDragFiles(-1, -1, false)";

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

impl std::task::Wake for Waker {
    fn wake(self: Arc<Self>) {
        EventLoopWaker::wake(&*self);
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
    start: Option<String>,
    /// With what a private window starts. Nothing for the others.
    private: Option<Settings>,
    waker: Waker,
    vault: &'static Vault,
    updates: Option<&'static Updates>,
    /// Private windows have none.
    door: Option<Door>,
    all: Option<Rc<Common>>,
    /// The oldest first.
    windows: Vec<Rc<Browser>>,
}

type DefaultNews = (Option<bool>, Option<String>);
/// Whose data gets deleted, as in [`Then::ForgetData`], and whether its saved sign-ins are gone.
type Forgotten = (Option<String>, bool);

/// The lists that the browser itself opens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Listed {
    Files,
    Menu,
    Places(Collection),
    Bookmark,
    Name,
    Settings,
    /// A menu of the bookmark bar that begins so far from the left.
    Marks(i32),
}

type Marks = ([u64; 2], Arc<[Mark]>);

/// The parts of the window.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Bar,
    Page,
    /// What an empty tab shows in the place of a page.
    Start,
    /// What the person can answer, over the page.
    Over,
}

/// After a page brought another tab to the front, or closed a list, what the person does was meant for
/// what was there before.
const CALM: Duration = Duration::from_millis(500);
/// How long a note about the zoom or the whole screen stays.
const SHORT: Duration = Duration::from_millis(1500);
const LONG: Duration = Duration::from_secs(5);
/// A page itself stops waiting for its pictures after 20 seconds.
const PATIENCE_TO_SAVE: Duration = Duration::from_secs(30);
const NOT_SAVED: &str = "The page couldn't be saved.";
/// In the notes that say who fills the screen.
const FILLS: &str = "fills the whole screen";
/// Finds the article of a page, and shows only that. The page can have a `module` of its own.
const READ: &str = concat!(
    "(() => { let module;",
    include_str!("../vendor/readability/Readability.js"),
    include_str!("reading.js"),
    "})()"
);
/// Says what there is in a page, so that it can be saved with everything that it shows.
const SAVE_PAGE: &str = concat!("(() => {", include_str!("saving.js"), "})()");
/// How the note about an open question of the vault begins.
const VAULT_ASKS: &str = "The vault has a question";
const SEARCH_WAITS: &str = "The search starts once your system has opened the settings.";
const EMPTY_START: [&str; 2] = [
    "Your websites will be here",
    "Once you have opened a few, new tabs show the ones that you open most, and your bookmarks. You \
     can switch that off in the settings.",
];
const PRIVATE_START: [&str; 2] = [
    "This window is private",
    "Once it closes, it forgets the pages that you opened, your cookies and what you wrote there. Files \
     that you save stay on your computer. Websites, and whoever runs your network, can still see what \
     you do.",
];
const PRIVATE_LIST: &str = "This window is private. It doesn't show what your other windows keep, \
     and what you change here is gone once it closes.";
const NOT_WRITTEN: &str = "RustyBrowser can't change its files at the moment. What you add to your \
     history, bookmarks and settings may not last, and what you remove may come back. Is the disk \
     full, or another RustyBrowser open? This one keeps trying.";
/// How long the mouse has to be over something before its tooltip comes.
const HOVER: Duration = Duration::from_millis(600);

/// The steps of the zoom, as other browsers have them.
const ZOOMS: [f32; 17] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

/// What is in the file with bookmarks that the person has chosen, or nothing if they chose none.
type Imported = Option<io::Result<import::Found>>;

type Picked = Pin<Box<dyn Future<Output = Option<Vec<PathBuf>>>>>;

/// The system's window for choosing files is open.
struct Picking {
    page: WebViewId,
    asker: Asker,
    /// Nothing once the page that asked is gone.
    picker: Option<FilePicker>,
    picked: Picked,
}

/// Who gets what the person writes with an input method, and where the letters appear.
#[derive(Clone, Copy, PartialEq)]
enum Writes {
    Nobody,
    /// The bar or a question. Each tells the system itself where it is.
    Browser,
    Page(DeviceIntRect),
}

/// A field in a page that the person writes in.
struct Field {
    id: EmbedderControlId,
    asker: Asker,
    place: DeviceIntRect,
}

enum Printed {
    Ready(Document),
    Says(String),
}

struct Tooltip {
    id: EmbedderControlId,
    text: String,
    /// Not before this, because the mouse passes many things on its way.
    from: Instant,
    is_shown: bool,
}

/// What a new window shows.
enum Start {
    Empty,
    /// What the person has typed, or what another program wants to open.
    Text(String),
    Page(Url),
    /// Tabs that were in another window. They load once the person looks at them. False if the window
    /// stays behind the others.
    Tabs(Session, bool),
    /// A tab from another window, and whether it's muted.
    Moved(Session, bool),
}

impl Start {
    fn is_behind(&self) -> bool {
        matches!(self, Self::Tabs(_, false))
    }
}

/// What all windows share.
struct Common {
    /// The one that the person used last comes last.
    windows: RefCell<Vec<Weak<Browser>>>,
    /// The windows to open next.
    wanted: RefCell<Vec<Start>>,
    /// How many windows there have been.
    opened: Cell<u64>,
    waker: Waker,
    servo: Servo,
    vault: &'static Vault,
    updates: Option<&'static Updates>,
    logins: RefCell<Logins<LoginField>>,
    passkeys: RefCell<Passkeys>,
    notes: Notes,
    clipboard: Rc<SystemClipboard>,
    finder: Finder,
    downloads: RefCell<Downloads>,
    memory: RefCell<Memory>,
    /// Files that have come since the window last looked.
    new_files: Arc<Mutex<Vec<NewFile>>>,
    /// More of a file has arrived, or it has ended.
    has_file_news: Arc<AtomicBool>,
    /// What others have brought that were started while this one runs. See [`Door`].
    visits: (Sender<Visit>, Receiver<Visit>),
    /// The same when it's found out, and what the person has to hear about it.
    defaults: (Sender<DefaultNews>, Receiver<DefaultNews>),
    /// Whether other programs open links here, as far as it's known.
    is_default: Cell<Option<bool>>,
    forgotten: (Sender<Forgotten>, Receiver<Forgotten>),
    /// The person chooses a file with bookmarks, or it's being read.
    importing: RefCell<Option<Receiver<Imported>>>,
    /// The browser only ends to start again.
    starts_again: Cell<bool>,
}

struct Browser {
    /// Servo tells it what pages do.
    this: Weak<Self>,
    all: Rc<Common>,
    window: Rc<Window>,
    /// The last one while the window didn't fill the screen.
    size: Cell<LogicalSize<f64>>,
    window_context: Rc<WindowRenderingContext>,
    /// All pages draw here, but only the one in front does. The window shows it below the bar.
    page_context: Rc<OffscreenRenderingContext>,
    pace: Rc<Pace>,
    bar: RefCell<Bar>,
    tabs: RefCell<Tabs<WebView>>,
    /// What pages and servers want to know, the oldest first.
    asks: RefCell<Vec<Ask>>,
    last_ask: Cell<u64>,
    /// The one that is over the page now.
    shown_ask: Cell<Option<u64>>,
    over: RefCell<Over>,
    start: RefCell<StartPage>,
    note: RefCell<Note>,
    /// Says that a website uses the camera or the microphone, while the bar with its tab is away.
    capture_sign: RefCell<Note>,
    /// What the browser says for a while.
    notice: RefCell<Option<(String, Instant)>>,
    tooltip: RefCell<Option<Tooltip>>,
    picking: RefCell<Option<Picking>>,
    /// What stands on the bookmark bar, and the versions of the bookmarks and folders that it's from.
    marks: RefCell<Option<Marks>>,
    /// The person drags files over the window.
    drag: RefCell<Option<Drag>>,
    /// A file that was dropped on a page that has no use for it.
    unwanted: RefCell<Option<PathBuf>>,
    /// The page that is being printed.
    printing: RefCell<Option<Job>>,
    /// Pages that say what is in them, so that they can be saved, and until when. Their tabs may be closed
    /// already. Nothing else keeps a page for that, because one that never answers would run on.
    saving: RefCell<Vec<(WebView, Instant)>>,
    /// What to print, once the window has the keyboard.
    document: RefCell<Option<Document>>,
    /// The page where the words are marked that the person looks for, and what it says about them.
    searched: RefCell<Option<WebView>>,
    found: Cell<Option<[u32; 2]>>,
    /// How high the bar was when the pages got their size.
    laid_out: Cell<u32>,
    /// What to print, once its sheets are ready, and what other threads say about it.
    printed: (Sender<Printed>, Receiver<Printed>),
    /// What to search for once it's known where, and the tab for it.
    search: RefCell<Option<(u64, String, Cause)>>,
    /// What is remembered of the tabs here.
    session: RefCell<Session>,
    /// A page has another address or title, or there are other tabs.
    has_moved: Cell<bool>,
    /// What the person may want to open when they've typed this.
    suggested: RefCell<(String, Vec<bar::Suggestion>)>,
    /// The mouse button that is down closed this list, so the list's button doesn't open it again.
    closed_list: Cell<Option<Listed>>,
    /// A closed page ends only if nothing here keeps it, so this only has its id.
    field: RefCell<Option<Field>>,
    writes: Cell<Writes>,
    /// What an input method writes in the page.
    composer: RefCell<Composer>,
    /// The page whose question the person answered, without doing anything in a page since.
    answered: Cell<Option<WebViewId>>,
    /// The key that saves or prints the page, unless the page does something else with it, as editors
    /// do.
    asked_to: RefCell<Option<(InputEventId, Order)>>,
    /// A page has the whole screen.
    is_page_full: Cell<bool>,
    /// The mouse has the bar out while the window is as large as the screen.
    is_bar_out: Cell<bool>,
    /// The website that the person was told of since the window fills the screen. None inside if it
    /// was an empty tab.
    named: RefCell<Option<Option<String>>>,
    /// The window had the whole screen before the page took it.
    was_full: Cell<bool>,
    /// The window has to leave the full screen, but some systems give it the keyboard then. So it
    /// waits until it has that.
    gets_small: Cell<bool>,
    /// How far the wheel was turned for the next step of the zoom.
    turned: Cell<f64>,
    /// Until when no input goes to pages.
    calm_until: Cell<Option<Instant>>,
    /// The mouse button that went down last.
    last_button: Cell<Option<MouseButton>>,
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
    /// The keys and buttons that went down for a page. No page hears that any other comes up: the
    /// letters of a password that was typed in another window, or the click that closed a list, are
    /// none of its business. It also doesn't hear of a key whose press only an input method got.
    keys_in_page: RefCell<HashMap<PhysicalKey, WebViewId>>,
    buttons_in_page: RefCell<HashMap<MouseButton, WebViewId>>,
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
    /// `start` is an address or something to search for. Without it, the window opens with an empty tab.
    pub fn new(
        event_loop: &EventLoop<Wake>,
        start: Option<String>,
        private: Option<private::Start>,
        vault: &'static Vault,
        updates: Option<&'static Updates>,
        door: Option<Door>,
    ) -> Self {
        let (start, settings) = match private {
            Some(private) => (private.address, Some(private.settings)),
            None => (start, None),
        };
        Self {
            start,
            private: settings,
            waker: Waker::new(event_loop.create_proxy()),
            vault,
            updates,
            door,
            all: None,
            windows: Vec::new(),
        }
    }

    fn open(&mut self, event_loop: &ActiveEventLoop, all: &Rc<Common>, start: Start) {
        let is_behind = start.is_behind();
        let window = Browser::open(event_loop, all.clone(), start);
        let mut windows = all.windows.borrow_mut();
        let place = if is_behind { 0 } else { windows.len() };
        windows.insert(place, Rc::downgrade(&window));
        drop(windows);
        self.windows.push(window);
    }
}

impl Common {
    fn new(
        waker: Waker,
        private: Option<Settings>,
        vault: &'static Vault,
        updates: Option<&'static Updates>,
    ) -> Self {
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
                // For passkeys.
                dom_credential_management_enabled: true,
                dom_notification_enabled: true,
                dom_exec_command_enabled: true,
                dom_composition_event_enabled: true,
                dom_geolocation_enabled: position::IS_THERE,
                dom_permissions_enabled: true,
                dom_webrtc_enabled: true,
                ..Preferences::default()
            })
            .event_loop_waker(Box::new(waker.clone()))
            .build();
        if let Some(updates) = updates {
            updates.begin(Box::new(waker.clone()));
        }

        let logins = {
            let waker = waker.clone();
            Logins::new(vault, move || waker.wake())
        };
        logins.listen();
        let wake = waker.clone();
        let passkeys = Passkeys::new(vault, move || wake.wake());
        let wake = waker.clone();
        dates::ASKED.listen(move || wake.wake());
        let wake = waker.clone();
        permissions::ASKED.listen(move || wake.wake());
        let wake = waker.clone();
        let notes = Notes::new(move || wake.wake());
        let wake = waker.clone();
        icons::CHANGED.listen(move || wake.wake());
        let wake = waker.clone();
        sounds::listen(move || wake.wake());
        let wake = waker.clone();
        captures::CHANGED.listen(move || wake.wake());
        let wake = waker.clone();
        vault.listen_for_questions(move || wake.wake());
        let new_files = Arc::<Mutex<Vec<NewFile>>>::default();
        let (files, wake) = (new_files.clone(), waker.clone());
        constellation::downloads::listen(move |file| {
            let mut files = files.lock().unwrap_or_else(PoisonError::into_inner);
            files.push(file);
            drop(files);
            wake.wake();
        });
        let wake = waker.clone();
        questions::listen_for_prints(move || wake.wake());
        let has_file_news = Arc::<AtomicBool>::default();
        let (news, wake) = (has_file_news.clone(), waker.clone());
        let downloads = Downloads::new(move || {
            news.store(true, Ordering::Relaxed);
            wake.wake();
        });

        let wake = waker.clone();
        let memory = match private {
            Some(settings) => Memory::private(settings),
            None => Memory::new(move || wake.wake()),
        };
        Self {
            windows: RefCell::default(),
            wanted: RefCell::default(),
            opened: Cell::new(0),
            waker,
            servo,
            vault,
            updates,
            logins: RefCell::new(logins),
            passkeys: RefCell::new(passkeys),
            notes,
            clipboard: Rc::default(),
            finder: Finder::new(),
            downloads: RefCell::new(downloads),
            memory: RefCell::new(memory),
            new_files,
            has_file_news,
            visits: channel(),
            defaults: channel(),
            is_default: Cell::default(),
            forgotten: channel(),
            importing: RefCell::default(),
            starts_again: Cell::new(false),
        }
    }

    /// The one that the person used last comes last.
    fn windows(&self) -> Vec<Rc<Browser>> {
        self.windows
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    /// Whether files get lost if the browser ends now.
    fn is_saving(&self) -> bool {
        self.downloads.borrow().are_arriving() || self.windows().iter().any(|it| it.is_saving())
    }

    fn window_of(&self, tab: WebViewId) -> Option<Rc<Browser>> {
        let has_it = |window: &Rc<Browser>| window.pages().contains(&tab);
        self.windows().into_iter().find(has_it)
    }

    /// Something is different that every window shows.
    fn show_changes(&self) {
        for window in self.windows() {
            window.is_changed.set(true);
        }
    }

    /// The window with the tab that has this number.
    fn window_with(&self, number: u64) -> Option<Rc<Browser>> {
        let has_it = |window: &Rc<Browser>| {
            let tabs = window.tabs.borrow();
            tabs.iter().any(|tab| tab.number == number)
        };
        self.windows().into_iter().find(has_it)
    }

    fn open_window(&self, start: Start) {
        self.wanted.borrow_mut().push(start);
        self.waker.wake();
    }

    /// Lets Servo handle everything that waits, and shows the result.
    fn spin_event_loop(&self) {
        self.servo.spin_event_loop();
        let windows = self.windows();
        // Servo reads what there is to draw first, and hears of a new address right after the new
        // page. So the page may only be there now. The old one is never drawn after that.
        let have_moved = windows
            .iter()
            .filter(|window| window.has_new_address.take());
        if have_moved.count() > 0 {
            self.servo.spin_event_loop();
        }
        self.look_at_changes();
        self.look_at_files(&windows);
        windows.iter().for_each(|window| window.warn());
        // What the person has to see comes up where they are.
        if let Some(last) = windows.last() {
            last.look_at_all();
        }
        for (tab, (print, asker)) in questions::take_prints() {
            if let Some(window) = self.window_of(tab) {
                window.begin_print(tab, print, asker);
            }
        }
        let has_asked = self.vault.has_asked();
        for window in windows {
            window.go_on_with(has_asked);
        }
    }

    /// Looks for what every window shows.
    fn look_at_changes(&self) {
        let has_update = self.updates.is_some_and(Updates::has_news);
        // A test can't press the button on every system.
        #[cfg(feature = "test-updates")]
        if has_update && let Some(window) = self.windows().pop() {
            window.update();
        }
        // All look, so that nothing stays behind.
        let has_icon = icons::CHANGED.take().is_some();
        let has_sound = sounds::CHANGED.take().is_some();
        let has_capture = captures::CHANGED.take().is_some();
        if has_update || has_icon || has_sound || has_capture {
            self.show_changes();
        }
    }

    /// Looks at the files that have come, and at those that have ended.
    fn look_at_files(&self, windows: &[Rc<Browser>]) {
        let new = {
            let mut new = self.new_files.lock();
            let new = new.as_deref_mut().map(std::mem::take);
            new.unwrap_or_default()
        };
        for file in new {
            if let Some(window) = file.tab.and_then(|tab| self.window_of(tab)) {
                window.judge_file(file);
            }
        }
        if !self.has_file_news.swap(false, Ordering::Relaxed) {
            return;
        }
        let mut downloads = self.downloads.borrow_mut();
        for file in downloads.take_ended() {
            let text = match &file.state {
                FileState::Saved(_) => format!("“{}” is in your Downloads folder.", file.name),
                FileState::Failed(reason) => format!("“{}”: {reason}.", file.name),
                _ => continue,
            };
            if let Some(window) = windows.last() {
                window.tell(text, LONG);
            }
        }
        self.show_changes();
    }
}

impl Browser {
    fn open(event_loop: &ActiveEventLoop, all: Rc<Common>, start: Start) -> Rc<Self> {
        let mut attributes = Window::default_attributes()
            .with_title("RustyBrowser")
            .with_min_inner_size(LogicalSize::new(400.0, 240.0))
            .with_active(!start.is_behind());
        // A small one has no size on Windows.
        let has_size = |window: &&Rc<Browser>| window.window.inner_size().width > 0;
        if let Some(last) = all.windows().last().filter(has_size) {
            attributes = attributes
                .with_inner_size(last.size.get())
                .with_maximized(frame::is_large(&last.window));
        } else if let Some(frame) = Frame::read() {
            attributes = frame.apply(attributes, event_loop);
        }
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
        let bar = Bar::new(window.clone(), &window_context).expect("could not set up the bar");
        let over = Over::new(window.clone(), &window_context).expect("could not set up lists");
        let start_page =
            StartPage::new(window.clone(), &window_context).expect("could not set up empty tabs");
        let [note, capture_sign] = [(); 2].map(|()| {
            let note = Note::new(window.clone(), &window_context);
            RefCell::new(note.expect("could not set up notes"))
        });
        let page_size = page_size(window.inner_size(), bar.height());
        let page_context = Rc::new(window_context.offscreen_context(page_size));

        // No window has as many tabs, so each tab of the browser has a number of its own.
        let tabs = Tabs::after(all.opened.replace(all.opened.get() + 1) << 32);
        let browser = Rc::new_cyclic(|this| Self {
            this: this.clone(),
            all,
            size: Cell::new(window.inner_size().to_logical(window.scale_factor())),
            window,
            window_context,
            page_context,
            pace,
            bar: RefCell::new(bar),
            tabs: RefCell::new(tabs),
            asks: RefCell::default(),
            last_ask: Cell::new(0),
            shown_ask: Cell::new(None),
            over: RefCell::new(over),
            start: RefCell::new(start_page),
            note,
            capture_sign,
            notice: RefCell::default(),
            tooltip: RefCell::default(),
            picking: RefCell::default(),
            marks: RefCell::default(),
            drag: RefCell::default(),
            unwanted: RefCell::default(),
            printing: RefCell::default(),
            saving: RefCell::default(),
            document: RefCell::default(),
            searched: RefCell::default(),
            found: Cell::default(),
            laid_out: Cell::default(),
            printed: channel(),
            search: RefCell::default(),
            session: RefCell::default(),
            has_moved: Cell::new(true),
            suggested: RefCell::default(),
            closed_list: Cell::new(None),
            field: RefCell::default(),
            writes: Cell::new(Writes::Nobody),
            composer: RefCell::default(),
            answered: Cell::new(None),
            asked_to: RefCell::default(),
            is_page_full: Cell::new(false),
            is_bar_out: Cell::new(false),
            named: RefCell::default(),
            was_full: Cell::new(false),
            gets_small: Cell::new(false),
            turned: Cell::new(0.0),
            calm_until: Cell::new(None),
            last_button: Cell::new(None),
            pointer: Cell::new(DevicePoint::zero()),
            part: Cell::new(Part::Page),
            buttons_down: Cell::new(0),
            modifiers: Cell::new(ModifiersState::empty()),
            title: RefCell::default(),
            is_hidden: Cell::new(false),
            has_hidden_frame: Cell::new(false),
            keys: RefCell::default(),
            keys_in_page: RefCell::default(),
            buttons_in_page: RefCell::default(),
            held: RefCell::default(),
            is_changed: Cell::new(true),
            moves: Cell::new(false),
            has_new_address: Cell::new(false),
            is_over: Cell::new(false),
        });
        // Those of the first window come from the disk later.
        browser.follow_settings(&Settings::default());
        match start {
            Start::Empty => {}
            Start::Text(text) => browser.open_text(text, Cause::Page),
            Start::Page(url) => browser.load(url, Cause::Person),
            Start::Tabs(tabs, _) => browser.restore(&tabs, true),
            Start::Moved(tab, is_muted) => {
                browser.restore(&tab, true);
                let number = browser.tabs.borrow().front().number;
                browser.mute(number, is_muted);
            }
        }
        if browser.page().is_none() {
            browser.show_front();
        }
        browser
    }

    fn is_private(&self) -> bool {
        self.all.memory.borrow().is_private()
    }

    /// Opens a private window with the page at this address, or an empty one.
    fn open_private(&self, address: Option<Url>) {
        let settings = self.all.memory.borrow().settings.clone();
        if let Err(error) = private::open(settings, address) {
            log(&format!("Could not open a private window: {error}"));
            self.tell("The private window couldn't be opened".into(), LONG);
        }
    }

    /// The page in front, unless the tab is empty.
    fn page(&self) -> Option<WebView> {
        self.tabs.borrow().front().page.clone()
    }

    /// The number of the tab that a page is in.
    fn tab_of(&self, page: &WebView) -> Option<u64> {
        self.tabs.borrow_mut().of(page).map(|tab| tab.number)
    }

    fn build(&self, page: WebViewBuilder) -> WebView {
        let page = page
            .hidpi_scale_factor(Scale::new(self.window.scale_factor() as f32))
            .clipboard_delegate(self.all.clipboard.clone());
        let page = match self.this.upgrade() {
            Some(this) => page.delegate(this),
            None => page,
        };
        let page = page.build();
        page.notify_theme_change(self.theme());
        page.set_page_zoom(self.all.memory.borrow().settings.zoom());
        page
    }

    fn theme(&self) -> Theme {
        let chosen = self.all.memory.borrow().settings.colors.theme();
        chosen.unwrap_or(match self.window.theme() {
            Some(winit::window::Theme::Dark) => Theme::Dark,
            _ => Theme::Light,
        })
    }

    /// The frame around the window is from the system, but follows what the person has chosen here.
    fn color_frame(&self) {
        let theme = self.all.memory.borrow().settings.colors.theme();
        // Without a choice, winit makes the frame dark there, and the window is light.
        let theme = theme.or(cfg!(target_os = "linux").then_some(Theme::Light));
        self.window.set_theme(theme.map(window_theme));
    }

    /// The system or the person has chosen between light and dark.
    fn change_theme(&self) {
        let theme = self.theme();
        for tab in self.tabs.borrow().iter() {
            if let Some(page) = &tab.page {
                page.notify_theme_change(theme);
            }
        }
        let event = WindowEvent::ThemeChanged(window_theme(theme));
        self.over.borrow_mut().hear(&event);
        self.start.borrow_mut().hear(&event);
        self.note.borrow_mut().hear(&event);
        self.capture_sign.borrow_mut().hear(&event);
        self.bar.borrow_mut().hear(&event);
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// Does what the person has chosen in the settings.
    fn set(&self, settings: Settings) {
        let before = self.all.memory.borrow_mut().choose(settings);
        for window in self.all.windows() {
            window.follow_settings(&before);
        }
    }

    fn follow_settings(&self, before: &Settings) {
        let settings = self.all.memory.borrow().settings.clone();
        if settings.colors != before.colors {
            self.color_frame();
            let is_dark = settings.colors.theme().map(|theme| theme == Theme::Dark);
            self.all.vault.set_theme(is_dark);
            self.change_theme();
        }
        for tab in self.tabs.borrow().iter() {
            if let Some(page) = &tab.page {
                self.set_zoom(page);
            }
        }
        permissions::choose(settings.permissions());
        BLOCKING.set_off(settings.with_ads);
        spelling::choose(settings.checks_spelling.then_some(settings.own_words));
        #[cfg(target_os = "linux")]
        rustybrowser_media::openh264::switch(settings.openh264);
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// Opens what the person has typed in the tab in front. A search waits until it's known where the
    /// person wants to search.
    fn open_text(&self, text: String, cause: Cause) {
        let search = self.all.memory.borrow().search();
        if search.is_none() && policy::is_search(&text) {
            let tab = self.tabs.borrow().front().number;
            self.search.replace(Some((tab, text, cause)));
            return self.tell(SEARCH_WAITS.into(), LONG);
        }
        match policy::destination(&text, search.unwrap_or_default()) {
            Some(url) => {
                self.load(url, cause);
            }
            None => self.bar.borrow_mut().edit(&text),
        }
    }

    /// Starts the search that has waited, if its tab is in front.
    fn start_search(&self) {
        if self.all.memory.borrow().search().is_none() {
            return;
        }
        let front = self.tabs.borrow().front().number;
        let search = self.search.borrow_mut().take_if(|(tab, ..)| *tab == front);
        if let Some((_, text, cause)) = search {
            (self.notice.borrow_mut()).take_if(|(notice, _)| notice == SEARCH_WAITS);
            self.open_text(text, cause);
        }
    }

    /// Opens an address in the tab in front.
    fn load(&self, url: Url, cause: Cause) {
        let front = self.tabs.borrow().front().number;
        self.search.borrow_mut().take_if(|(tab, ..)| *tab == front);
        self.all.vault.person_opens(url.host_str());
        let page = self.page();
        if let Some(page) = &page {
            self.leave_page(page);
        }
        let is_new = page.is_none();
        let page = page.unwrap_or_else(|| {
            self.build(WebViewBuilder::new(
                &self.all.servo,
                self.page_context.clone(),
            ))
        });
        page.load_request(if cause == Cause::Address {
            by_person(url.clone())
        } else {
            UrlRequest::new(url.clone())
        });
        let mut tabs = self.tabs.borrow_mut();
        let tab = tabs.front_mut();
        if tab.is_muted {
            sounds::mute(page.id(), true);
        }
        tab.page = Some(page);
        tab.opened = Some(url);
        tab.is_waiting = true;
        tab.files = Files::default();
        tab.cause = cause;
        drop(tabs);
        self.has_moved.set(true);
        if is_new {
            self.show_front();
        }
    }

    fn pages(&self) -> Vec<WebViewId> {
        let tabs = self.tabs.borrow();
        let pages = tabs.iter().filter_map(|tab| tab.page.as_ref());
        pages.map(WebView::id).collect()
    }

    fn number_of(&self, page: WebViewId) -> Option<u64> {
        let tabs = self.tabs.borrow();
        let is_it = |tab: &&Tab<WebView>| tab.page.as_ref().is_some_and(|it| it.id() == page);
        tabs.iter().find(is_it).map(|tab| tab.number)
    }

    /// The window closes, and others stay.
    fn leave(&self) {
        self.has_moved.set(true);
        // A name that the person has just typed there counts.
        self.close_lists();
        self.remember();
        let session = self.session.take();
        self.all.memory.borrow_mut().close_window(session);
        let mut windows = self.all.windows.borrow_mut();
        windows.retain(|window| !window.ptr_eq(&self.this));
        drop(windows);
        let tabs = self.tabs.replace(Tabs::new());
        for page in tabs.iter().filter_map(|tab| tab.page.as_ref()) {
            self.drop_all_asks(page);
        }
        let asks = self.asks.take();
        if asks.iter().any(Ask::is_about_settings)
            && let Some(window) = self.all.windows().last()
        {
            window.ask(Ask::lost_settings(window.next_ask()));
        }
        self.release();
        // They remember without this one's tabs.
        for window in self.all.windows() {
            window.has_moved.set(true);
        }
    }

    /// The pages and the window refer to each other, so neither would ever end.
    fn release(&self) {
        drop(self.tabs.replace(Tabs::new()));
        drop((self.searched.take(), self.printing.take()));
        drop((self.saving.take(), self.drag.take()));
    }

    fn rest_composer(&self) {
        let events = self.composer.borrow_mut().rest();
        for event in events {
            self.page_input(InputEvent::Ime(event));
        }
    }

    /// What an input method shows stays where it is when the person clicks, and the system must not go on
    /// with it then.
    fn end_word(&self) {
        self.rest_composer();
        let end = self.composer.borrow_mut().leave();
        if let Some(end) = end {
            self.page_input(InputEvent::Ime(end));
            self.window.set_ime_allowed(false);
            self.writes.set(Writes::Nobody);
            self.follow_field();
        }
    }

    /// Returns when to look again.
    fn follow_composer(&self) -> Option<Instant> {
        let given_up = self.composer.borrow().given_up_at()?;
        if given_up > Instant::now() {
            return Some(given_up);
        }
        self.rest_composer();
        None
    }

    /// Returns when this window has something to do again.
    fn prepare_to_wait(&self) -> Option<Instant> {
        // The person can also end it with the button of the system.
        if cfg!(target_os = "macos")
            && self.is_page_full.get()
            && self.window.fullscreen().is_none()
        {
            self.leave_full_screen();
        }
        if self.gets_small.get() && self.has_keyboard() {
            // On Wayland, the window only knows later how large it is, also if it has just become full.
            self.window.set_fullscreen(None);
            self.gets_small.set(self.window.fullscreen().is_some());
        }
        let ends = [
            self.follow_composer(),
            self.follow_files(),
            self.end_saving(),
            self.end_notice(),
            self.end_offers(),
            self.remember(),
        ];
        ends.into_iter().flatten().min()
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
            } else if self.is_hidden.get() && self.printing.borrow().is_none() {
                page.hide();
            }
        }
        // Not before the others are hidden, because they all draw in the same place.
        if let Some(page) = front.filter(|_| !self.is_hidden.get()) {
            page.show();
        }
    }

    /// Opens an address from the page in front in another tab, which stays behind it.
    fn load_behind(&self, request: UrlRequest) {
        let url = request.url.as_url().clone();
        if !policy::may_open(&url) {
            return;
        }
        let front = self.tabs.borrow().front().number;
        self.all.vault.person_opens(url.host_str());
        let page = WebViewBuilder::new(&self.all.servo, self.page_context.clone());
        let page = self.build(page);
        page.load_request(request);
        let mut tabs = self.tabs.borrow_mut();
        tabs.open_for(front, page.clone());
        if let Some(tab) = tabs.of(&page) {
            tab.opened = Some(url);
            tab.is_waiting = true;
            tab.cause = Cause::Person;
        }
        drop(tabs);
        self.show_pages();
        self.has_moved.set(true);
        self.is_changed.set(true);
    }

    /// Brings everything in line with the tabs after another one came to the front.
    fn show_front(&self) {
        self.has_moved.set(true);
        // A tab from before that nobody has looked at yet.
        let address = {
            let tabs = self.tabs.borrow();
            let front = tabs.front();
            front.opened.clone().filter(|_| front.page.is_none())
        };
        if let Some(address) = address {
            return self.load(address, Cause::Person);
        }
        self.end_print();
        self.leave_full_screen();
        // Lists belong to what the person was just doing.
        self.close_lists();
        self.tooltip.replace(None);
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
        self.follow_field();
    }

    fn carry_out(self: &Rc<Self>, order: Order) {
        let page = self.page();
        match (order, page) {
            (Order::Open(text), _) => self.open_text(text, Cause::Address),
            (Order::NewTab, _) => {
                self.tabs.borrow_mut().open();
                self.show_front();
            }
            (Order::OpenWindow, _) => self.all.open_window(Start::Empty),
            (Order::OpenPrivate, _) => self.open_private(None),
            (Order::ShowTab(number), _) => {
                if let Some(window) = self.all.window_with(number) {
                    window.go_to(|tabs| tabs.show(number));
                    if !Rc::ptr_eq(&window, self) {
                        window.come_to_front();
                    }
                }
            }
            (Order::CloseTab(number), _) => {
                if let Some(window) = self.all.window_with(number) {
                    window.close(number);
                }
            }
            (Order::MoveTab(number, place), _) => {
                self.arrange(|tabs| tabs.move_to(number, place));
            }
            (Order::PinTab(number, is_pinned), _) => {
                self.arrange(|tabs| tabs.pin(number, is_pinned));
            }
            (Order::MuteTab(number, is_muted), _) => self.mute(number, is_muted),
            (Order::StopCaptures(number), _) => self.stop_captures(number),
            (Order::BeginGroup(tab, left), _) => {
                let mut group = None;
                self.arrange(|tabs| group = tabs.begin_group(tab, GROUP_COLORS.len()));
                if let Some(group) = group {
                    self.edit_group(group, left);
                }
            }
            (Order::JoinGroup(tab, group), _) => self.arrange(|tabs| tabs.join(tab, group)),
            (Order::MoveGroup(group, is_forward), _) => {
                self.arrange(|tabs| tabs.move_group(group, is_forward));
            }
            (Order::FoldGroup(group, is_folded), _) => self.fold_group(group, is_folded),
            (Order::ShowGroupMenu(group, left), page) => self.show_group_menu(page, group, left),
            (Order::OpenInGroup(group), _) => {
                let last = self.tabs.borrow().in_group(group).pop();
                if let Some(last) = last {
                    self.go_to(|tabs| {
                        tabs.show(last);
                        tabs.open();
                    });
                }
            }
            (Order::EditGroup(group, left), _) => self.edit_group(group, left),
            (Order::KeepGroup(group, name, color), _) => self.keep_group(group, &name, color),
            (Order::EndGroup(group), _) => self.arrange(|tabs| tabs.end_group(group)),
            (Order::CloseGroup(group), _) => {
                let all = self.tabs.borrow().in_group(group);
                // First, or each one that comes to the front in between would load its page.
                self.fold_group(group, true);
                for tab in all {
                    self.close(tab);
                }
            }
            (Order::ShowTabMenu(number, left), page) => self.show_tab_menu(page, number, left),
            (Order::ReloadTab(number), _) => {
                let page = self.page_in(number);
                if let Some(page) = page {
                    self.leave_page(&page);
                    page.reload();
                }
            }
            (Order::CopyTab(number), _) => {
                if let Some(address) = self.address_in(number) {
                    self.go_to(|tabs| {
                        tabs.show(number);
                        tabs.open();
                    });
                    self.load(address, Cause::Person);
                }
            }
            (Order::MoveToWindow(number), _) => {
                let signs = (self.tabs.borrow().iter())
                    .find(|tab| tab.number == number)
                    .map(|tab| (tab.is_pinned, tab.is_muted));
                if let Some((is_pinned, is_muted)) = signs
                    && let Some(address) = self.address_in(number).filter(policy::may_open)
                    && self.drop_tab(number)
                {
                    let tab = Session {
                        addresses: vec![address.into()],
                        pinned: usize::from(is_pinned),
                        ..Session::default()
                    };
                    self.all.open_window(Start::Moved(tab, is_muted));
                }
            }
            (Order::CloseOthers(number, only_after), _) => {
                let others = self.tabs.borrow().others(number, only_after);
                // First, or each one that comes to the front in between would load its page.
                if others.contains(&self.tabs.borrow().front().number) {
                    self.go_to(|tabs| tabs.show(number));
                }
                for other in others {
                    self.close(other);
                }
            }
            (Order::ShowVault, _) => {
                self.leave_full_screen();
                if self.all.vault.is_asking() {
                    self.say_vault_asks();
                }
                self.all.vault.show_window();
            }
            (Order::Update, _) => self.update(),
            (Order::FindLogins, Some(page)) => {
                // The list that comes gets the keys.
                self.bar.borrow_mut().leave();
                if let Some(field) = field_in(page.id()) {
                    let page = logins::Page::new(page.id(), &field);
                    self.all.logins.borrow_mut().find(page);
                }
            }
            (Order::MakeUpPassword, Some(page)) => {
                self.bar.borrow_mut().leave();
                if let Some(field) = field_in(page.id()) {
                    self.make_up_password(&page, field);
                }
            }
            (Order::SaveLogin, Some(page)) => self.all.logins.borrow_mut().save(page.id()),
            (Order::ShowFiles, page) => self.show_files(page),
            (Order::ShowMenu, page) => self.show_menu(page),
            (Order::ShowHistory, page) => self.show_places(page, Collection::History),
            (Order::ShowBookmarks, page) => self.show_places(page, Collection::Bookmarks),
            (Order::ForgetData, _) => {
                if let Some(site) = self.site_in_front() {
                    self.ask(Ask::data(self.next_ask(), Some(site)));
                }
            }
            (Order::BecomeDefault, _) => self.become_default(),
            (Order::ForgetAllData, _) => self.ask(Ask::data(self.next_ask(), None)),
            (Order::ShowTabs, page) => self.show_places(page, Collection::Tabs),
            (Order::ShowSettings, page) => self.show_settings(page),
            (Order::Set(settings), _) => self.set(settings),
            (Order::Reopen, _) => {
                let last = self.all.memory.borrow_mut().reopen();
                match last {
                    Some(Closed::Tab(tab)) => self.restore(&tab, true),
                    Some(Closed::Windows(windows)) => {
                        let is_free =
                            self.page().is_none() && self.tabs.borrow().iter().count() == 1;
                        self.bring_back(windows, is_free, true);
                    }
                    None => {}
                }
            }
            (Order::Suggest(text), _) => {
                let found = self.suggest(&text);
                self.suggested.replace((text, found));
            }
            (Order::Mark, Some(page)) => self.mark(&page),
            (Order::EditMark(address), _) => self.edit_mark(&address, false),
            (Order::KeepMark(address, parts), _) => self.keep_mark(&address, parts),
            (Order::RemoveMark(address), _) => {
                let mut memory = self.all.memory.borrow_mut();
                memory.bookmarks.remove(&address);
                memory.has_changed();
                self.all.show_changes();
            }
            (Order::ShowMarkMenu(address, left), page) => {
                let lines = vec![
                    Some(("Open in new tab", Order::OpenBehind(address.clone()), true)),
                    None,
                    Some(("Edit bookmark", Order::EditMark(address.clone()), true)),
                    Some(("Remove bookmark", Order::RemoveMark(address), true)),
                ];
                self.show_menu_of_marks(page, left, lines);
            }
            (Order::ShowFolder(name, left), page) => self.show_folder(page, &name, left),
            (Order::ShowFolderMenu(name, left), page) => {
                let lines = vec![
                    Some(("Rename folder", Order::EditFolder(name.clone(), left), true)),
                    None,
                    Some((
                        "Remove folder, keep bookmarks",
                        Order::RenameFolder(name.clone(), String::new()),
                        true,
                    )),
                    Some((
                        "Remove folder and bookmarks",
                        Order::RemoveFolder(name, left),
                        true,
                    )),
                ];
                self.show_menu_of_marks(page, left, lines);
            }
            (Order::EditFolder(name, left), _) => self.edit_name(NameForm {
                of: Named::Folder(name.clone()),
                name,
                beside: self.below_bar(left),
            }),
            (Order::RenameFolder(name, new), _) => self.rename_folder(&name, &new),
            (Order::RemoveFolder(name, left), page) => {
                let count = self.in_folder(&name).len();
                let bookmarks = if count == 1 { "bookmark" } else { "bookmarks" };
                let text = format!("Really remove {count} {bookmarks}");
                let lines = vec![Some((&*text, Order::RemoveFolderNow(name), true))];
                self.show_menu_of_marks(page, left, lines);
            }
            (Order::RemoveFolderNow(name), _) => {
                let marks = self.in_folder(&name);
                let mut memory = self.all.memory.borrow_mut();
                for address in marks.iter().filter_map(|mark| mark.address.as_ref()) {
                    memory.bookmarks.remove(address);
                }
                memory.has_changed();
                self.all.show_changes();
            }
            (Order::ShowOtherMarks(first, left), page) => {
                if let Some(marks) = self.marks() {
                    self.show_marks(page, marks.get(first..).unwrap_or_default(), left);
                }
            }
            (Order::SwitchMarks, _) => {
                let mut settings = self.all.memory.borrow().settings.clone();
                settings.shows_bookmarks = !settings.shows_bookmarks;
                self.set(settings);
            }
            (Order::OpenBeside(address), _) => {
                if let Ok(url) = Url::parse(&address) {
                    self.load_beside(url, Cause::Address);
                }
            }
            (Order::OpenBehind(address), _) => {
                if let Ok(url) = Url::parse(&address) {
                    self.load_behind(by_person(url));
                }
            }
            (Order::Reload, Some(page)) => {
                self.leave_page(&page);
                page.reload();
            }
            (Order::Stop, Some(page)) => self.stop(&page),
            (Order::SwitchBlocking, Some(page)) => {
                if let Some(site) = page.url().as_ref().and_then(blocking::site) {
                    let mut settings = self.all.memory.borrow().settings.clone();
                    if !settings.with_ads.remove(&site) {
                        settings.with_ads.insert(site);
                    }
                    self.set(settings);
                    return self.carry_out(Order::Reload);
                }
            }
            (Order::Save, Some(page)) => self.save_page(&page),
            (Order::Print, _) => self.print(false),
            (Order::SavePdf, _) => self.print(true),
            (Order::Read, Some(page)) => self.read(&page),
            (Order::ShowSource, Some(page)) => self.show_source(&page),
            (Order::Search, Some(_)) => {
                self.leave_full_screen();
                self.close_lists();
                self.bar.borrow_mut().search();
            }
            (Order::Find(words, step), page) => self.find(page, &words, step),
            (Order::Back, Some(page)) if page.can_go_back() => {
                self.leave_page(&page);
                page.go_back(1);
            }
            (Order::Forward, Some(page)) if page.can_go_forward() => {
                self.leave_page(&page);
                page.go_forward(1);
            }
            _ => {}
        }
        self.is_changed.set(true);
    }

    fn update(&self) {
        if self.all.updates.is_some() {
            self.finish(Closing::Update);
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

    /// Marks these words in the page, and no others anywhere else.
    fn find(&self, page: Option<WebView>, words: &str, step: i32) {
        let last = self.searched.take();
        if let Some(last) = last.filter(|last| words.is_empty() || Some(last) != page.as_ref()) {
            let nothing = Find::Words(String::new(), Step::Stay);
            last.evaluate_javascript(nothing.script(), |_| {});
        }
        // Paper shows no marks.
        let is_free = !words.is_empty() && self.printing.borrow().is_none();
        let Some(page) = page.filter(|_| is_free) else {
            self.found.set(None);
            return;
        };
        if step == 0 {
            // The count of the last words says nothing about these, and a busy page answers late.
            self.found.set(None);
        }
        let step = match step {
            0 => Step::Here,
            1.. => Step::Next,
            _ => Step::Back,
        };
        let script = Find::Words(words.to_owned(), step).script();
        let this = self.this.clone();
        let asked = page.id();
        self.searched.replace(Some(page.clone()));
        page.evaluate_javascript(script, move |answer| {
            let Some(this) = this.upgrade() else { return };
            // The person can be in another tab by now.
            if this.searched.borrow().as_ref().map(WebView::id) != Some(asked) {
                return;
            }
            // Otherwise a newer question is on its way.
            if let Ok(JSValue::String(text)) = answer {
                let found = Found::read(&text);
                this.found.set(found.map(|it| [it.number, it.count]));
                this.is_changed.set(true);
                this.all.waker.wake();
            }
        });
    }

    /// Opens the text that a page is written in, in a tab beside it. The server is asked for it again.
    fn show_source(&self, page: &WebView) {
        let Some(url) = page.url().filter(downloads::can_fetch) else {
            return;
        };
        self.close_lists();
        self.all.vault.person_opens(url.host_str());
        let source = WebViewBuilder::new(&self.all.servo, self.page_context.clone());
        let source = self.build(source);
        let mut request = by_person(url.clone());
        let mark = HeaderValue::from_static("1");
        request.headers.insert(constellation::SOURCE, mark);
        source.load_request(request);
        self.go_to(|tabs| {
            let front = tabs.front().number;
            let new = tabs.open_for(front, source.clone());
            if let Some(tab) = tabs.of(&source) {
                tab.opened = Some(url);
                tab.is_waiting = true;
            }
            tabs.show(new);
        });
    }

    /// Shows only the article of a page, or all of it again.
    fn read(&self, page: &WebView) {
        self.close_lists();
        let this = self.this.clone();
        page.evaluate_javascript(READ, move |answer| {
            if let Some(this) = this.upgrade()
                && !matches!(answer, Ok(JSValue::Boolean(true)))
            {
                this.tell("There is no article on this page.".into(), LONG);
                this.all.waker.wake();
            }
        });
    }

    /// Prints the page in front or saves it as a PDF, once it has drawn all of its sheets.
    fn print(&self, is_file: bool) {
        let Some(page) = self.page() else { return };
        if self.printing.borrow().is_some() {
            return;
        }
        if self.shown_question() {
            // The page may wait for the end of it.
            page.evaluate_javascript(printing::DONE, |_| {});
            return;
        }
        self.leave_full_screen();
        self.close_lists();
        let url = page.url();
        let title = shown_text::clean(&page.page_title().unwrap_or_default(), 100);
        let title = if title.is_empty() {
            url.map_or("Page".into(), |url| Address::of(&url).site)
        } else {
            title
        };
        let waker = self.all.waker.clone();
        let paper = printing::default_paper();
        let job = Job::begin(page, title, paper, is_file, move || waker.wake());
        self.printing.replace(Some(job));
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// Shows the page as before. Without a job, nothing happens.
    fn end_print(&self) -> Option<printing::Unpacked> {
        let job = self.printing.take()?;
        let scale = Scale::new(self.window.scale_factor() as f32);
        job.page.set_hidpi_scale_factor(scale);
        self.set_zoom(&job.page);
        let sheets = job.end();
        self.resize();
        Some(sheets)
    }

    fn go_on_printing(&self) {
        while let Ok(printed) = self.printed.1.try_recv() {
            match printed {
                Printed::Ready(document) => {
                    self.document.replace(Some(document));
                }
                Printed::Says(text) => self.tell(text, LONG),
            }
        }
        // The system's window could come up while the person types somewhere else.
        if self.has_keyboard()
            && let Some(document) = self.document.take()
        {
            let (sender, waker) = (self.printed.0.clone(), self.all.waker.clone());
            printing::print(&self.window, document, move |text| {
                let _ = sender.send(Printed::Says(text));
                waker.wake();
            });
        }
        let mut printing = self.printing.borrow_mut();
        let Some(job) = &mut *printing else { return };
        let number = job.number();
        let state = job.go_on();
        let has_more = job.number() != number;
        let (page, is_file) = (job.page.clone(), job.is_file);
        drop(printing);
        match state {
            printing::State::Working if has_more => self.draw_soon(),
            printing::State::Working => {}
            printing::State::Done => {
                let Some(sheets) = self.end_print() else {
                    return;
                };
                let (sender, waker) = (self.printed.0.clone(), self.all.waker.clone());
                let writing = is_file.then(Writing::begin);
                thread::spawn(move || {
                    let _writing = writing;
                    let Some(document) = sheets.finish() else {
                        return;
                    };
                    let _ = sender.send(if is_file {
                        Printed::Says(printing::save(document))
                    } else {
                        Printed::Ready(document)
                    });
                    waker.wake();
                });
            }
            printing::State::IsPdf => {
                self.end_print();
                self.save_page(&page);
            }
            printing::State::Failed(reason) => {
                self.end_print();
                self.tell(reason.into(), LONG);
            }
        }
    }

    /// A page wants to be printed.
    fn begin_print(&self, tab: WebViewId, print: Print, asker: Asker) {
        let page = self.tabs.borrow().iter().find_map(|it| {
            let page = it.page.clone();
            page.filter(|page| page.id() == tab)
        });
        let Some(page) = page.filter(|_| questions::is_shown(tab, &asker)) else {
            return;
        };
        let is_front = self.page().as_ref() == Some(&page);
        match print {
            Print::Now
                if is_front
                    && self.has_keyboard()
                    && !self.is_page_held()
                    && self.printing.borrow().is_none() =>
            {
                self.print(false);
            }
            Print::Now | Print::Ask => {
                // A page that another one wrote into has no address.
                let site = match &asker.address {
                    Some(url) if url.scheme() != "about" => address_of(&asker).site,
                    _ => "The page in this tab".into(),
                };
                self.ask(Ask::print(self.next_ask(), page, &site).by(asker));
            }
            Print::No => page.evaluate_javascript(printing::DONE, |_| {}),
            Print::Part => self.tell("Only whole pages can be printed so far.".into(), LONG),
        }
    }

    /// Saves the page with its pictures, styles and fonts in one file. If it has none of that, such as a
    /// picture, or if it can't tell, the server is asked for it again.
    fn save_page(&self, page: &WebView) {
        let Some(url) = page.url() else { return };
        let title = page.page_title().unwrap_or_default();
        let title = if title.trim().is_empty() {
            Address::of(&url).site
        } else {
            title.replace(['/', '\\'], "_")
        };
        if self.saving.borrow().iter().any(|(it, _)| it == page) {
            return;
        }
        self.tell("Saving the page…".into(), LONG);
        let end = Instant::now() + PATIENCE_TO_SAVE;
        self.saving.borrow_mut().push((page.clone(), end));
        let (this, tab) = (self.this.clone(), page.id());
        let script = format!("{SAVE_ALL}{SAVE_PAGE}");
        page.evaluate_javascript(script, move |answer| {
            let Some(this) = this.upgrade() else { return };
            let mut saving = this.saving.borrow_mut();
            let page = saving.iter().position(|(page, _)| page.id() == tab);
            let page = page.map(|index| saving.remove(index).0);
            drop(saving);
            // Otherwise it's too late.
            let Some(page) = page else { return };
            let page = this.all.window_of(tab).is_some().then_some(page);
            let Ok(JSValue::String(text)) = answer else {
                // The server would answer a tab that is closed.
                return match page {
                    Some(page) => this.fetch(&page, by_person(url)),
                    None => this.tell(NOT_SAVED.into(), LONG),
                };
            };
            let (feed, parts, stop) = constellation::downloads::channel();
            let size = text.len() as u64;
            feed.send(FilePart::Bytes(text.into_bytes()));
            feed.send(FilePart::End(End::Whole));
            let file = NewFile {
                starter: None,
                name: Some(format!("{title}.html")),
                size: Some(size),
                kind: Some("text/html".into()),
                tab: Some(tab),
                was_chosen: true,
                url: url.into(),
                parts,
                stop,
            };
            this.save_file(file, page, true);
        });
    }

    /// Gives up on pages that don't say what is in them. Returns when to look again.
    fn end_saving(&self) -> Option<Instant> {
        let now = Instant::now();
        let count = self.saving.borrow().len();
        self.saving.borrow_mut().retain(|(_, end)| now < *end);
        if self.saving.borrow().len() < count {
            self.tell(NOT_SAVED.into(), LONG);
        }
        self.saving.borrow().iter().map(|(_, end)| *end).min()
    }

    /// Whether something gets lost if the window closes now.
    fn is_saving(&self) -> bool {
        let printing = self.printing.borrow();
        !self.saving.borrow().is_empty() || printing.as_ref().is_some_and(|job| job.is_file)
    }

    /// Gets the file at this address for the person. Its server doesn't hear which page it was on.
    fn fetch(&self, page: &WebView, mut request: UrlRequest) {
        if !downloads::can_fetch(request.url.as_url()) {
            return;
        }
        self.all.vault.person_opens(request.url.host_str());
        if let Some(tab) = self.tabs.borrow_mut().of(page) {
            tab.files = Files::default();
        }
        let mark = HeaderValue::from_static("1");
        request.headers.insert(constellation::SAVE, mark);
        page.load_request(request);
    }

    /// Stops the page that loads, and the one that is on its way.
    fn stop(&self, page: &WebView) {
        self.drop_asks(page);
        page.evaluate_javascript(constellation::STOP, |_| {});
        if let Some(tab) = self.tabs.borrow_mut().of(page) {
            tab.is_waiting = false;
        }
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// Loads the page again, and all that belongs to it.
    fn reload_all(self: &Rc<Self>) {
        self.all.servo.network_manager().clear_cache();
        self.carry_out(Order::Reload);
    }

    /// Gives the page the zoom of its website. One that is printed gets it at the end.
    fn set_zoom(&self, page: &WebView) {
        let printing = self.printing.borrow();
        if printing.as_ref().is_some_and(|job| job.page == *page) {
            return;
        }
        if let Some(url) = page.url() {
            let zoom = self.all.memory.borrow().settings.zoom_at(&url);
            if (page.page_zoom() - zoom).abs() > 0.01 {
                page.set_page_zoom(zoom);
            }
        }
    }

    fn zoom(&self, change: impl FnOnce(f32) -> f32) {
        let page = self.page().filter(|_| self.printing.borrow().is_none());
        let Some((page, url)) = page.and_then(|page| Some((page.clone(), page.url()?))) else {
            return;
        };
        let zoom = change(page.page_zoom());
        let mut settings = self.all.memory.borrow().settings.clone();
        settings.set_zoom_at(&url, zoom);
        self.set(settings);
        self.close_lists();
        self.tell(format!("{}%", (zoom * 100.0).round()), SHORT);
    }

    /// Says something for a while.
    fn tell(&self, text: String, time: Duration) {
        // Who fills the screen, and how to leave that, matters more.
        let names = |(text, _): &(String, Instant)| text.contains(FILLS);
        if !self.notice.borrow().as_ref().is_some_and(names) {
            self.notice.replace(Some((text, Instant::now() + time)));
        }
        self.draw_soon();
    }

    /// Without this, nobody would know why the pages do nothing. The vault's window can be behind this
    /// one, and some systems don't let it come to the front.
    fn say_vault_asks(&self) {
        if !self.waits_for_vault() && !self.all.vault.is_asking() {
            let text = "Another window says something about a passkey. Close that first.";
            return self.tell(text.into(), LONG);
        }
        let passkeys = self.all.passkeys.borrow();
        let about = passkeys
            .site()
            .map(|site| format!(" about a passkey for {site}"));
        let about = about.unwrap_or_default();
        let text = format!("{VAULT_ASKS}{about}. Its window may be behind this one.");
        self.tell(text, LONG);
    }

    /// Takes the notice away when its time is over, and shows a tooltip when that has come. Returns
    /// when it has to do so next.
    fn end_notice(&self) -> Option<Instant> {
        let mut notice = self.notice.borrow_mut();
        let now = Instant::now();
        if notice.take_if(|(_, end)| now >= *end).is_some() {
            self.draw_soon();
        }
        if let Some(job) = &*self.printing.borrow() {
            if now >= job.next() {
                self.all.waker.wake();
            }
            return Some(job.next());
        }
        let end = notice.as_ref().map(|(_, end)| *end);
        let mut tooltip = self.tooltip.borrow_mut();
        let is_over = |tooltip: &mut Tooltip| !questions::is_under_mouse(tooltip.id);
        if tooltip.take_if(is_over).is_some() {
            self.draw_soon();
        }
        let next = tooltip.as_mut().map(|tooltip| {
            if now >= tooltip.from && !tooltip.is_shown {
                tooltip.is_shown = true;
                self.draw_soon();
            }
            // The page may not say that the mouse has left it.
            tooltip.from.max(now + Duration::from_millis(100))
        });
        // It stays hidden while a notice is there.
        end.or(next)
    }

    /// Takes the button away for logins that nobody saves. Returns when it has to do so next.
    fn end_offers(&self) -> Option<Instant> {
        let (has_ended, next) = self.all.logins.borrow_mut().end_offers(Instant::now());
        if has_ended {
            self.is_changed.set(true);
            self.draw_soon();
        }
        next
    }

    /// A page has the whole screen, or gives it back.
    fn set_page_full(&self, is_full: bool) {
        if self.is_page_full.replace(is_full) == is_full {
            return;
        }
        if is_full {
            let was_full = !self.gets_small.take() && self.window.fullscreen().is_some();
            self.was_full.set(was_full);
        }
        if self.was_full.get() {
            // It was the person who made the window large.
        } else if is_full {
            self.window
                .set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            self.gets_small.set(true);
        }
        if is_full {
            let address = address(self.tabs.borrow().front());
            let site = address
                .map(|url| Address::of(&url).site)
                .unwrap_or_default();
            // This one matters more than any other that is there.
            let text = format!("{site} {FILLS}. Press Esc to go back.");
            self.notice.replace(Some((text, Instant::now() + LONG)));
        } else {
            self.notice.replace(None);
            // If the window stays as large, the person hears again who fills it.
            self.named.replace(None);
        }
        // The page gets the room of the bar, or gives it back.
        self.resize();
    }

    /// Whether a page may show something that takes the keyboard. The person may be typing a password
    /// into another window.
    fn has_keyboard(&self) -> bool {
        // The window can hear late that the vault's has come up.
        self.window.has_focus() && !self.all.vault.is_asking()
    }

    fn leave_full_screen(&self) {
        if self.is_page_full.get() {
            for tab in self.tabs.borrow().iter() {
                if let Some(page) = &tab.page {
                    page.exit_fullscreen();
                }
            }
            self.set_page_full(false);
        }
    }

    fn switch_window_full(&self) {
        if self.is_page_full.get() {
            return self.leave_full_screen();
        }
        let is_small = self.window.fullscreen().is_none();
        self.window
            .set_fullscreen(is_small.then_some(Fullscreen::Borderless(None)));
        self.is_bar_out.set(false);
        self.notice.replace(None);
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// Whether the person gave the window the whole screen. On macOS, the bar stays then, as in other
    /// programs there.
    fn is_window_full(&self) -> bool {
        !cfg!(target_os = "macos")
            && !self.is_page_full.get()
            && !self.gets_small.get()
            && self.window.fullscreen().is_some()
    }

    /// Whether the bar lies over the page, and only while the person needs it.
    fn is_bar_over_page(&self) -> bool {
        self.is_window_full() && self.page().is_some()
    }

    /// While the bar is away, a page could draw one with another address. So the person hears where they
    /// are, each time that it changes.
    fn name_site(&self) {
        let site = self.is_window_full().then(|| {
            let address = address(self.tabs.borrow().front());
            address.map(|url| Address::of(&url).site)
        });
        if self.named.replace(site.clone()) == site {
            return;
        }
        let Some(site) = site else {
            if !self.is_page_full.get() {
                (self.notice.borrow_mut()).take_if(|(text, _)| text.contains("Press F11"));
            }
            return;
        };
        let text = match site {
            Some(site) => format!("{site} {FILLS}. Press F11 to go back. Tabs are at the top."),
            None => "Press F11 to leave the full screen.".into(),
        };
        // It also takes the place of the note about the last website.
        self.notice.replace(Some((text, Instant::now() + LONG)));
        self.draw_soon();
    }

    fn next_ask(&self) -> u64 {
        self.last_ask.set(self.last_ask.get() + 1);
        self.last_ask.get()
    }

    fn ask(&self, ask: Ask) {
        let is_front = ask.fits(self.page().as_ref());
        if ask.is_question() {
            // The person has to see whose question it is.
            if is_front {
                self.leave_full_screen();
            }
        } else {
            // It can come long after the click. The person is somewhere else by now, and would take it
            // for what they have just opened.
            let is_other = |open: &Ask| !open.is_question() && !open.is_same_page(&ask);
            if ask.is_from_page() && self.look_at_ask(is_other) == Some(true) {
                return;
            }
            self.close_lists();
            if !is_front || self.shown_question() {
                return;
            }
        }
        self.tooltip.replace(None);
        let mut asks = self.asks.borrow_mut();
        // Otherwise nobody would see that closing did something. And after a request for a passkey, a
        // page has to wait for its other questions as long as if the vault had asked.
        if ask.closing().is_some() || ask.is_about_passkey() {
            asks.insert(0, ask);
        } else {
            asks.push(ask);
        }
        drop(asks);
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// Whether the page in front waits for the person.
    fn shown_question(&self) -> bool {
        let front = self.page();
        let asks = self.asks.borrow();
        self.waits_for_vault()
            || (asks.iter()).any(|ask| ask.is_question() && ask.fits(front.as_ref()))
    }

    /// Whether the vault works on a passkey.
    fn waits_for_vault(&self) -> bool {
        self.all.passkeys.borrow().is_waiting()
    }

    /// A page has asked for a passkey, and has no answer yet. Until then, no page gets anything from
    /// the person, or shows them anything new. Otherwise it could tell what they see now: the window
    /// of the vault, or that there is no passkey. The one that asked can have led to another, or have
    /// closed its tab.
    fn is_page_held(&self) -> bool {
        self.waits_for_vault() || self.all.windows().iter().any(|it| it.tells_of_passkey())
    }

    fn tells_of_passkey(&self) -> bool {
        self.asks.borrow().iter().any(Ask::is_about_passkey)
    }

    /// Which one is over the page now.
    fn place_of_ask(&self) -> Option<usize> {
        let front = self.page();
        let waits = self.waits_for_vault();
        let asks = self.asks.borrow();
        (asks.iter()).position(|ask| ask.fits(front.as_ref()) && !(waits && ask.is_from_page()))
    }

    /// Looks at what is over the page now, if there is something.
    fn look_at_ask<T>(&self, look: impl FnOnce(&Ask) -> T) -> Option<T> {
        let place = self.place_of_ask()?;
        self.asks.borrow().get(place).map(look)
    }

    fn is_asked(&self) -> bool {
        self.look_at_ask(|_| ()).is_some()
    }

    /// Takes the ones away that this is true for. Whoever asked hears that there is no answer.
    fn take_asks(&self, is_over: impl Fn(&Ask) -> bool) -> bool {
        let taken: Vec<_> = self
            .asks
            .borrow_mut()
            .extract_if(.., |ask| is_over(ask))
            .collect();
        if !taken.is_empty() {
            self.is_changed.set(true);
            self.draw_soon();
        }
        !taken.is_empty()
    }

    /// The person leaves this page, or loads it again.
    fn leave_page(&self, page: &WebView) {
        self.drop_asks(page);
        permissions::start_over(page.id());
    }

    fn drop_asks(&self, page: &WebView) {
        DANGERS.forget(page.id());
        self.take_asks(|ask| ask.page.as_ref() == Some(page) && !ask.is_about_file());
        if let Some(picking) = &mut *self.picking.borrow_mut()
            && picking.page == page.id()
        {
            picking.picker = None;
        }
    }

    /// The tab closes, so not even a question about a file can stay, nor a login that was sent. No
    /// answer means no.
    fn drop_all_asks(&self, page: &WebView) {
        self.drop_asks(page);
        self.all.logins.borrow_mut().forget(page.id());
        self.take_asks(|ask| ask.page.as_ref() == Some(page));
    }

    /// A tab got a file in the place of a page.
    fn judge_file(&self, file: NewFile) {
        let mut tabs = self.tabs.borrow_mut();
        let is_it = |tab: &&mut Tab<WebView>| {
            let page = tab.page.as_ref();
            page.is_some_and(|page| Some(page.id()) == file.tab)
        };
        let Some(tab) = tabs.iter_mut().find(is_it) else {
            return;
        };
        tab.is_waiting = false;
        let Some(page) = tab.page.clone() else { return };
        // The person clicked on a link that opened the tab only for this file.
        let is_empty = page.url().is_none_or(|url| url.as_str() == "about:blank");
        let is_over = tab.opener.is_some() && is_empty;
        let verdict = tab.files.judge(file.was_chosen || is_over);
        drop(tabs);
        match verdict {
            Verdict::Save if is_over => {
                self.end_tab(&page);
                self.save_file(file, None, true);
            }
            Verdict::Save => self.save_file(file, Some(page), true),
            Verdict::Ask => self.save_file(file, Some(page), false),
            Verdict::Refuse => {
                let (site, _) = downloads::source_of(&file);
                self.tell(format!("More files from {site} weren't saved."), LONG);
            }
        }
    }

    /// Nobody needs the tab any more. If another page opened it, that one comes back. Otherwise the tab
    /// stays, empty.
    fn end_tab(&self, page: &WebView) {
        self.drop_all_asks(page);
        let is_front = self.page().as_ref() == Some(page);
        let mut tabs = self.tabs.borrow_mut();
        let Some(tab) = tabs.of(page) else { return };
        let (number, opener) = (tab.number, tab.opener);
        tab.empty();
        if opener.is_some() && tabs.close(number) && is_front {
            tabs.show(opener.unwrap_or_default());
        }
        drop(tabs);
        if is_front {
            // The page chose this moment, and the next click may have been meant for it.
            self.keep_calm();
            self.show_front();
        }
        self.is_changed.set(true);
    }

    /// Begins to save a file. The person has to answer first if they didn't choose it, or if it can do
    /// harm.
    fn save_file(&self, file: NewFile, page: Option<WebView>, was_chosen: bool) {
        let is_program = downloads::is_program(&downloads::name_of(&file));
        let mut downloads = self.all.downloads.borrow_mut();
        let keep = downloads.save(file, is_program || !was_chosen);
        let ask = keep
            .zip(downloads.iter().next_back())
            .map(|(keep, file)| Ask::file(self.next_ask(), page, file, was_chosen, keep));
        drop(downloads);
        if let Some(ask) = ask {
            self.ask(ask);
        }
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// The list that is open below its button.
    fn open_list(&self) -> Option<Listed> {
        let listed = self.look_at_ask(|ask| match &ask.what {
            What::Files(_) => Some(Listed::Files),
            What::Places(places) => Some(Listed::Places(places.kind)),
            What::Settings(_) => Some(Listed::Settings),
            What::Bookmark(_) => Some(Listed::Bookmark),
            What::Name(_) => Some(Listed::Name),
            _ if ask.is_browser_menu() => Some(Listed::Menu),
            _ => ask.menu_left().map(Listed::Marks),
        });
        listed.flatten()
    }

    /// Whether this list can come now. If it's there already, it goes.
    fn may_list(&self, list: Listed) -> bool {
        let is_open = self.open_list() == Some(list);
        if is_open {
            self.close_lists();
        }
        !is_open && self.closed_list.get() != Some(list)
    }

    /// Where the bar's lists hang.
    fn corner(&self) -> egui::Rect {
        self.below_bar(self.room().right() as i32 - 8)
    }

    fn show_menu(&self, page: Option<WebView>) {
        if self.may_list(Listed::Menu) {
            let can_reopen = self.all.memory.borrow().can_reopen();
            let (number, has_vault) = (self.next_ask(), self.all.vault.is_there());
            self.ask(Ask::browser(
                number,
                page,
                can_reopen,
                has_vault,
                self.corner(),
            ));
        }
    }

    fn page_in(&self, number: u64) -> Option<WebView> {
        let tabs = self.tabs.borrow();
        let tab = tabs.iter().find(|tab| tab.number == number)?;
        tab.page.clone()
    }

    /// Changes the order of the tabs.
    fn arrange(&self, change: impl FnOnce(&mut Tabs<WebView>)) {
        change(&mut self.tabs.borrow_mut());
        self.has_moved.set(true);
        self.is_changed.set(true);
        self.draw_soon();
    }

    /// Shows what can be done with a tab, `left` points from the left end of the window.
    fn show_tab_menu(&self, page: Option<WebView>, number: u64, left: i32) {
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.iter().find(|tab| tab.number == number) else {
            return;
        };
        let (is_pinned, address) = (tab.is_pinned, address(tab));
        let has_address = address.is_some();
        let can_move = address.as_ref().is_some_and(policy::may_open);
        let can_close = |only_after| !tabs.others(number, only_after).is_empty();
        let pin = if is_pinned { "Unpin tab" } else { "Pin tab" };
        // Also while the page doesn't use them, or it could stop whenever the person wants to do that.
        let capture = (tab.page.as_ref()).and_then(|page| {
            let used = captures::of(page.id());
            let origin = page.url().map(|url| url.origin().ascii_serialization());
            let allowed = origin.map(|it| permissions::allowed_captures(page.id(), &it));
            capture(&(&used | &allowed.unwrap_or_default()))
        });
        let capture = capture.map(|capture| format!("Turn off {}", capture.name()));
        let is_muted = tab.is_muted;
        let mute = if is_muted { "Unmute tab" } else { "Mute tab" };
        let mut lines = vec![
            Some(("Reload tab", Order::ReloadTab(number), tab.page.is_some())),
            Some(("Duplicate tab", Order::CopyTab(number), has_address)),
            Some((
                "Move to new window",
                Order::MoveToWindow(number),
                can_move && tabs.iter().count() > 1,
            )),
            Some((pin, Order::PinTab(number, !is_pinned), true)),
            Some((mute, Order::MuteTab(number, !is_muted), true)),
            capture
                .as_ref()
                .map(|line| (&**line, Order::StopCaptures(number), true)),
            None,
            Some(("Close tab", Order::CloseTab(number), true)),
            Some((
                "Close other tabs",
                Order::CloseOthers(number, false),
                can_close(false),
            )),
            Some((
                "Close tabs to the right",
                Order::CloseOthers(number, true),
                can_close(true),
            )),
            None,
            Some((
                "Reopen closed tab",
                Order::Reopen,
                self.all.memory.borrow().can_reopen(),
            )),
        ];
        // Those of the groups come at the end, so that the others are always in the same place.
        let others = tabs.groups().iter();
        let others = others.filter(|group| tab.group != Some(group.number));
        let others: Vec<_> = others.map(|it| (join_line(it), it.number)).collect();
        lines.push(None);
        lines.push(Some((
            "Add to new group",
            Order::BeginGroup(number, left),
            tab.group.is_none_or(|group| tabs.in_group(group).len() > 1),
        )));
        lines
            .extend((others.iter()).map(|(line, group)| {
                Some((&**line, Order::JoinGroup(number, Some(*group)), true))
            }));
        if tab.group.is_some() {
            let leave = Order::JoinGroup(number, None);
            lines.push(Some(("Remove from group", leave, true)));
        }
        drop(tabs);
        let beside = self.below_bar(left);
        self.ask(Ask::tab(self.next_ask(), page, lines, beside));
    }

    fn show_group_menu(&self, page: Option<WebView>, group: u64, left: i32) {
        let is_folded = {
            let tabs = self.tabs.borrow();
            let mut groups = tabs.groups().iter();
            let Some(group) = groups.find(|it| it.number == group) else {
                return;
            };
            group.is_folded
        };
        let fold = if is_folded { "Show tabs" } else { "Hide tabs" };
        let lines = vec![
            Some(("New tab in group", Order::OpenInGroup(group), true)),
            Some(("Change name and color", Order::EditGroup(group, left), true)),
            Some((fold, Order::FoldGroup(group, !is_folded), true)),
            None,
            Some(("Ungroup", Order::EndGroup(group), true)),
            Some(("Close group", Order::CloseGroup(group), true)),
        ];
        let beside = self.below_bar(left);
        self.ask(Ask::tab(self.next_ask(), page, lines, beside));
    }

    fn edit_group(&self, number: u64, left: i32) {
        let form = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(group) = tabs.group_mut(number) else {
                return;
            };
            NameForm {
                of: Named::Group {
                    number,
                    color: group.color,
                },
                name: group.name.clone(),
                beside: self.below_bar(left),
            }
        };
        self.edit_name(form);
    }

    fn edit_name(&self, form: NameForm) {
        if self.may_list(Listed::Name) {
            // It has a field of its own to type in.
            self.bar.borrow_mut().leave();
            self.leave_full_screen();
            self.ask(Ask::name(self.next_ask(), form));
        }
    }

    fn keep_group(&self, number: u64, name: &str, color: usize) {
        self.arrange(|tabs| {
            if let Some(group) = tabs.group_mut(number) {
                group.name = shown_text::clean(name, 40);
                group.color = color;
            }
        });
    }

    fn fold_group(&self, group: u64, is_folded: bool) {
        self.go_to(|tabs| {
            if !tabs.fold(group, is_folded) {
                // Something has to be in front.
                tabs.open();
                tabs.join(tabs.front().number, None);
                tabs.fold(group, is_folded);
            }
        });
        self.arrange(|_| ());
    }

    /// Where a menu hangs that begins so far from the left.
    fn below_bar(&self, left: i32) -> egui::Rect {
        // A list brings the bar out.
        let top = if self.is_bar_over_page() {
            self.bar.borrow().height() as f32 / self.window.scale_factor() as f32
        } else {
            self.room().top()
        };
        let corner = egui::pos2(left.max(8) as f32, top + 4.0);
        egui::Rect::from_min_max(corner, corner)
    }

    fn show_menu_of_marks(
        &self,
        page: Option<WebView>,
        left: i32,
        lines: Vec<Option<(&str, Order, bool)>>,
    ) {
        if self.may_list(Listed::Marks(left)) {
            let beside = self.below_bar(left);
            self.ask(Ask::marks(self.next_ask(), page, lines, beside));
        }
    }

    /// What stands on the bookmark bar, if the person wants it.
    fn marks(&self) -> Option<Arc<[Mark]>> {
        let memory = self.all.memory.borrow();
        if !memory.settings.shows_bookmarks || memory.is_private() {
            return None;
        }
        let state = [memory.bookmarks.version, memory.folders.version];
        let mut last = self.marks.borrow_mut();
        if let Some((_, marks)) = last.as_ref().filter(|(of, _)| *of == state) {
            return Some(marks.clone());
        }
        let sorted = memory.folders.sort(&memory.bookmarks);
        let folders = sorted.folders.iter().map(|(name, _)| Mark {
            name: name.to_string(),
            address: None,
        });
        let marks: Arc<[_]> = folders.chain(sorted.others.into_iter().map(mark)).collect();
        last.replace((state, marks.clone()));
        Some(marks)
    }

    /// Shows a menu with these bookmarks and folders.
    fn show_marks(&self, page: Option<WebView>, marks: &[Mark], left: i32) {
        /// Nobody looks through more, and the list can search.
        const MOST: usize = 200;
        let lines = marks.iter().take(MOST).map(|mark| {
            let order = match &mark.address {
                Some(address) => Order::Open(address.clone()),
                None => Order::ShowFolder(mark.name.clone(), left),
            };
            Some((&*mark.name, order, true))
        });
        let mut lines: Vec<_> = lines.collect();
        if marks.len() > MOST {
            lines.extend([None, Some(("All bookmarks", Order::ShowBookmarks, true))]);
        }
        self.show_menu_of_marks(page, left, lines);
    }

    fn show_folder(&self, page: Option<WebView>, name: &str, left: i32) {
        self.show_marks(page, &self.in_folder(name), left);
    }

    fn in_folder(&self, name: &str) -> Vec<Mark> {
        let memory = self.all.memory.borrow();
        let sorted = memory.folders.sort(&memory.bookmarks);
        let mut folders = sorted.folders.iter();
        let folder = folders.find(|(folder, _)| *folder == name);
        let places = folder.map(|(_, places)| &**places).unwrap_or_default();
        places.iter().map(|place| mark(place)).collect()
    }

    fn rename_folder(&self, name: &str, new: &str) {
        let mut memory = self.all.memory.borrow_mut();
        memory.folders.rename(name, new);
        memory.has_changed();
        self.all.show_changes();
    }

    /// Lets the person change a bookmark.
    fn edit_mark(&self, address: &str, is_new: bool) {
        if !self.may_list(Listed::Bookmark) {
            return;
        }
        let bookmark = {
            let memory = self.all.memory.borrow();
            let Some(place) = memory.bookmarks.get(address) else {
                return;
            };
            let sorted = memory.folders.sort(&memory.bookmarks);
            Bookmark {
                address: address.into(),
                link: link(place),
                is_new,
                name: shown_text::clean(&place.title, 200),
                folder: memory.folders.of(address).into(),
                folders: (sorted.folders.iter())
                    .map(|(name, _)| name.to_string())
                    .collect(),
                warning: self.memory_warning(),
                beside: self.corner(),
            }
        };
        // It has fields of its own to type in.
        self.bar.borrow_mut().leave();
        self.leave_full_screen();
        self.ask(Ask::bookmark(self.next_ask(), bookmark));
    }

    fn keep_mark(&self, address: &str, [name, folder]: [String; 2]) {
        let mut memory = self.all.memory.borrow_mut();
        // Another list may have removed it meanwhile.
        if memory.bookmarks.has_kept(address) {
            memory.bookmarks.rename(address, &name);
            memory.folders.put(address, &folder);
            memory.has_changed();
            self.all.show_changes();
        }
    }

    fn show_places(&self, page: Option<WebView>, kind: Collection) {
        if !self.may_list(Listed::Places(kind)) {
            return;
        }
        // It has a field of its own to type in.
        self.bar.borrow_mut().leave();
        self.leave_full_screen();
        let warning = self.memory_warning();
        let mut places = Places {
            kind,
            is_private: self.is_private(),
            warning,
            words: String::new(),
            state: None,
            rows: Vec::new(),
            count: 0,
            is_sure: false,
            has_imported: false,
            removes_imported: false,
            imported: None,
            has_bar: self.all.memory.borrow().settings.shows_bookmarks,
            beside: self.corner(),
        };
        self.fill_places(&mut places);
        self.ask(Ask::places(self.next_ask(), page, places));
    }

    /// Says so if nothing outlives this run of the browser.
    fn memory_warning(&self) -> Option<String> {
        if self.is_private() {
            return Some(PRIVATE_LIST.into());
        }
        let memory = self.all.memory.borrow();
        if memory.lacks_something() {
            return Some(NOT_WRITTEN.into());
        }
        memory.problem().map(|reason| {
            format!(
                "This is gone once RustyBrowser closes, because it can't be kept safely: {reason}."
            )
        })
    }

    fn show_settings(&self, page: Option<WebView>) {
        if !self.may_list(Listed::Settings) {
            return;
        }
        self.bar.borrow_mut().leave();
        self.leave_full_screen();
        let choices = Choices {
            site: self.site_in_front(),
            now: self.all.memory.borrow().settings.clone(),
            warning: self.memory_warning(),
            is_default: self.all.is_default.get(),
            has_vault: self.all.vault.is_there(),
            beside: self.corner(),
        };
        // It can have changed in the meantime.
        if !self.is_private() {
            self.ask_system(|| (default_browser::is_default(), None));
        }
        self.ask(Ask::settings(self.next_ask(), page, choices));
    }

    /// Finds the pages for a list again, if there is something new.
    fn fill_places(&self, list: &mut Places) {
        const MOST: usize = 200;
        if list.kind == Collection::Tabs {
            return self.fill_tabs(list);
        }
        let are_marked = list.kind == Collection::Bookmarks;
        let memory = self.all.memory.borrow();
        let all = if are_marked {
            &memory.bookmarks
        } else {
            &memory.history
        };
        let state = Some((list.words.clone(), [all.version, memory.folders.version]));
        if list.state == state {
            return;
        }
        list.state = state;
        list.has_imported = are_marked && all.has_imported();
        let (found, now) = (all.list(&list.words), now());
        list.count = found.len();
        list.rows = (found.into_iter().take(MOST))
            .map(|place| over::Page {
                address: place.address.clone(),
                link: link(place),
                title: shown_text::clean(&place.title, 100),
                about: match memory.folders.of(&place.address) {
                    folder if are_marked && !folder.is_empty() => {
                        // The address needs room beside it.
                        let folder = shown_text::clean(folder, 30);
                        format!("{folder}, {}", places::ago(place.time, now).to_lowercase())
                    }
                    _ => places::ago(place.time, now),
                },
            })
            .collect();
    }

    /// Finds the open tabs of all windows with the words in the list.
    fn fill_tabs(&self, list: &mut Places) {
        let words = places::words(&list.words);
        list.rows.clear();
        // The one that the person uses comes first.
        for window in self.all.windows().iter().rev() {
            let is_here = window.this.ptr_eq(&self.this);
            let tabs = window.tabs.borrow();
            let front = tabs.front().number;
            let pages = tabs.iter().map(|tab| {
                let shown = shown_tab(tab);
                let address = address(tab).map(|url| shown_text::link(&url));
                over::Page {
                    address: tab.number.to_string(),
                    link: address.unwrap_or_default(),
                    title: shown.name,
                    about: match shown.sound {
                        _ if is_here && tab.number == front => "In front",
                        _ if let Some(capture) = shown.capture => match capture {
                            Capture::Microphone => "Listens",
                            Capture::Camera | Capture::Both => "Uses the camera",
                        },
                        Sound::Heard => "Plays sound",
                        Sound::Muted => "Muted",
                        Sound::None if is_here => "",
                        Sound::None => "Other window",
                    }
                    .into(),
                }
            });
            let found = pages.filter(|page| places::has(&page.link, &page.title, &words));
            list.rows.extend(found);
        }
        list.count = list.rows.len();
    }

    /// Mutes a tab, or lets it be heard again.
    fn mute(&self, number: u64, is_muted: bool) {
        if let Some(tab) = (self.tabs.borrow_mut().iter_mut()).find(|tab| tab.number == number) {
            tab.is_muted = is_muted;
            if let Some(page) = &tab.page {
                sounds::mute(page.id(), is_muted);
            }
        }
        self.is_changed.set(true);
        self.draw_soon();
    }

    fn stop_captures(&self, number: u64) {
        let page = {
            let tabs = self.tabs.borrow();
            let tab = tabs.iter().find(|tab| tab.number == number);
            tab.and_then(|tab| tab.page.clone())
        };
        if let Some(page) = page {
            let origin = page.url().map(|url| url.origin().ascii_serialization());
            permissions::stop_captures(page.id(), origin);
        }
    }

    fn do_with_place(self: &Rc<Self>, wish: Wish) {
        const HOUR: u64 = 60 * 60;
        match wish {
            Wish::Open(address) => {
                self.close_lists();
                self.carry_out(Order::Open(address));
            }
            Wish::OpenBehind(address) => self.carry_out(Order::OpenBehind(address)),
            Wish::Edit(address) => {
                self.close_lists();
                self.carry_out(Order::EditMark(address));
            }
            Wish::Remove(address) => {
                let are_marked = self.open_list() == Some(Listed::Places(Collection::Bookmarks));
                let mut memory = self.all.memory.borrow_mut();
                if are_marked {
                    memory.bookmarks.remove(&address);
                } else {
                    memory.history.remove(&address);
                    memory.forget_sites();
                }
                memory.has_changed();
            }
            Wish::ForgetHour => {
                let start = now().saturating_sub(HOUR);
                self.all.memory.borrow_mut().forget_since(start);
            }
            Wish::ForgetAll => self.all.memory.borrow_mut().forget_since(0),
            Wish::Import => self.import_bookmarks(),
            Wish::RemoveImported => {
                let mut memory = self.all.memory.borrow_mut();
                let removed = memory.bookmarks.remove_imported();
                memory.has_changed();
                drop(memory);
                self.say_in_bookmarks(import::removed(removed));
            }
        }
    }

    /// The registrable domain of the page in front.
    fn site_in_front(&self) -> Option<String> {
        address(self.tabs.borrow().front()).and_then(|url| registered(&url))
    }

    /// Deletes what a website has stored, or what all have. The cookies go at once. The rest
    /// waits for the vault, which may have to ask, because a page that loads again would get its saved
    /// sign-in back.
    fn forget_data(&self, site: Option<String>) {
        // What has changed since the last time isn't saved then, also if the browser closes before the
        // vault has its answer.
        sign_ins::forget(site.as_deref());
        let (vault, sender) = (self.all.vault, self.all.forgotten.0.clone());
        let waker = self.all.waker.clone();
        thread::spawn(move || {
            let is_gone = vault.forget_sign_ins(site.as_deref());
            let _ = sender.send((site, is_gone));
            waker.wake();
        });
    }

    /// The person has clicked on a link in another program, or started the browser once more.
    fn look_at_visits(&self) {
        for visit in self.all.visits.1.try_iter() {
            if !visit.accept() {
                continue;
            }
            let is_empty = {
                let tabs = self.tabs.borrow();
                let front = tabs.front();
                let searches = self.search.borrow().as_ref().map(|(tab, ..)| *tab);
                front.page.is_none() && front.opened.is_none() && searches != Some(front.number)
            };
            if !is_empty {
                self.tabs.borrow_mut().open();
                self.show_front();
            }
            if let Some(text) = visit.text {
                self.open_text(text, Cause::Page);
            }
            self.come_to_front();
        }
    }

    fn come_to_front(&self) {
        self.window.set_minimized(false);
        self.window.focus_window();
        // Wayland doesn't let a window do that. It can only ask for the person's attention.
        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let kind = winit::window::UserAttentionType::Informational;
            self.window.request_user_attention(Some(kind));
        }
    }

    /// The system can take a moment to say what its default browser is.
    fn ask_system(&self, ask: impl FnOnce() -> DefaultNews + Send + 'static) {
        let (sender, waker) = (self.all.defaults.0.clone(), self.all.waker.clone());
        thread::spawn(move || {
            let _ = sender.send(ask());
            waker.wake();
        });
    }

    fn become_default(&self) {
        // Some desktops need several seconds. What comes of it takes the place of this.
        let text = "Making RustyBrowser your default browser …";
        self.tell(text.into(), Duration::from_secs(30));
        self.ask_system(|| {
            let text = match default_browser::become_default() {
                Ok(text) => text.to_owned(),
                Err(error) => {
                    let reason = shown_text::clean(&error.to_string(), 200);
                    format!("RustyBrowser couldn't become the default browser: {reason}")
                }
            };
            (default_browser::is_default(), Some(text))
        });
    }

    fn look_at_default(&self) {
        for (is_default, news) in self.all.defaults.1.try_iter() {
            self.all.is_default.set(is_default);
            self.all.show_changes();
            if let Some(news) = news {
                self.tell(news, LONG);
            }
        }
    }

    fn look_at_forgotten(&self) {
        for (site, is_gone) in self.all.forgotten.1.try_iter() {
            sign_ins::forget(site.as_deref());
            let stored = StorageType::Local | StorageType::Session;
            let data = self.all.servo.site_data_manager();
            let names = match &site {
                Some(site) => vec![site.clone()],
                None => (data.site_data(stored).iter())
                    .map(SiteData::name)
                    .collect(),
            };
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            data.clear_site_data(&names, stored);
            // Websites can recognize the browser by a file that only it has.
            self.all.servo.network_manager().clear_cache();
            let is_one = |url: Url| site.is_none() || registered(&url) == site;
            for window in self.all.windows() {
                let tabs = window.tabs.borrow();
                let pages = (tabs.iter()).filter(|tab| address(tab).is_some_and(is_one));
                let pages: Vec<_> = pages.filter_map(|tab| tab.page.clone()).collect();
                drop(tabs);
                for page in pages {
                    window.leave_page(&page);
                    page.reload();
                }
            }
            let text = if is_gone {
                "The data is deleted."
            } else {
                "Deleted, but saved sign-ins may still be in the vault. Start the browser again and \
                 repeat this."
            };
            self.tell(text.into(), LONG);
        }
    }

    /// Lets the person choose a file with bookmarks, and reads it on another thread.
    fn import_bookmarks(&self) {
        if self.all.importing.borrow().is_some() {
            return;
        }
        let file = rfd::AsyncFileDialog::new()
            .set_parent(&*self.window)
            .set_title("Choose the bookmarks that another browser has exported")
            .add_filter("Bookmarks", &["html", "htm"])
            .pick_file();
        let (sender, imported) = channel();
        let waker = self.all.waker.clone();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().build();
            let file = runtime.ok().and_then(|runtime| runtime.block_on(file));
            let _ = sender.send(file.map(|file| import::read(file.path(), now())));
            waker.wake();
        });
        self.all.importing.replace(Some(imported));
    }

    /// Adds the bookmarks from the file, once they are there and also those that the person has already.
    fn look_at_import(&self) {
        if !self.all.memory.borrow().is_ready() {
            return;
        }
        let imported = match self.all.importing.borrow().as_ref().map(Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => return,
            Some(imported) => imported.ok().flatten(),
        };
        self.all.importing.replace(None);
        let Some(imported) = imported else { return };
        let text = match imported {
            Ok(found) => {
                let mut memory = self.all.memory.borrow_mut();
                let added = memory.add_bookmarks(&found.places);
                let is_full = memory.bookmarks.is_full();
                self.all.show_changes();
                import::result(&found, added, is_full)
            }
            Err(error) => {
                log(&format!("Could not read the bookmarks: {error}"));
                "This file couldn't be read.".into()
            }
        };
        self.say_in_bookmarks(text);
    }

    /// Says something in the list of bookmarks, or over the page if that isn't open.
    fn say_in_bookmarks(&self, text: String) {
        let mut asks = self.asks.borrow_mut();
        let list = asks.iter_mut().find_map(|ask| match &mut ask.what {
            What::Places(list) if list.kind == Collection::Bookmarks => Some(list),
            _ => None,
        });
        match list {
            Some(list) => list.imported = Some(text),
            None => self.tell(text, LONG),
        }
        self.is_changed.set(true);
        self.draw_soon();
    }

    fn suggest(&self, text: &str) -> Vec<bar::Suggestion> {
        let memory = self.all.memory.borrow();
        let found = places::suggest(
            &memory.history,
            &memory.bookmarks,
            text,
            bar::SUGGESTIONS,
            now(),
        );
        let found = found.into_iter().filter_map(|(place, is_marked)| {
            Some(bar::Suggestion {
                address: Url::parse(&place.address).ok()?,
                title: shown_text::clean(&place.title, 100),
                is_marked,
            })
        });
        found.collect()
    }

    /// Marks the page if it isn't yet, and shows its bookmark.
    fn mark(&self, page: &WebView) {
        // It would be gone with the window.
        let url = page.url().filter(|_| !self.is_private());
        let Some((address, url)) = url.and_then(|url| Some((places::whole(&url)?, url))) else {
            return;
        };
        // It may be one of them already, with a name and a folder.
        if !self.all.memory.borrow().is_ready() {
            let text = "Your bookmarks aren't there yet. Please try again in a moment.";
            return self.tell(text.into(), LONG);
        }
        let title = page.page_title().filter(|title| !title.starts_with(FAILED));
        let title = title.unwrap_or_default();
        let is_new = {
            let mut memory = self.all.memory.borrow_mut();
            let is_new = !memory.bookmarks.has(&url);
            if is_new {
                memory.bookmarks.visit(&url, &title, now(), Cause::Person);
                memory.folders.put(&address, "");
                memory.has_changed();
                self.all.show_changes();
            }
            is_new
        };
        self.edit_mark(&address, is_new);
    }

    /// Opens windows again. The first one's tabs can come here. `is_wanted` says whether the person has
    /// asked for them just now.
    fn bring_back(&self, windows: Vec<Session>, is_here: bool, is_wanted: bool) {
        let mut windows = windows.into_iter();
        if is_here && let Some(first) = windows.next() {
            self.restore(&first, is_wanted);
        }
        let mut is_active = is_wanted && !is_here;
        for window in windows {
            let start = Start::Tabs(window, std::mem::take(&mut is_active));
            self.all.open_window(start);
        }
    }

    fn restore(&self, last: &Session, is_wanted: bool) {
        let addresses = last.addresses.iter().enumerate().filter_map(|(place, it)| {
            let is_in = |group: &Grouped| place >= group.first && place - group.first < group.count;
            let address = Url::parse(it).ok().filter(policy::may_open)?;
            Some((address, last.groups.iter().position(is_in)))
        });
        let groups = last.groups.iter().map(|group| Group {
            name: shown_text::clean(&group.name, 40),
            color: group.color,
            is_folded: group.is_folded,
            ..Group::default()
        });
        let groups: Vec<_> = groups.collect();
        // The person can already have begun something else.
        let is_free = is_wanted || self.page().is_none() && self.search.borrow().is_none();
        let front = is_free.then_some(last.front);
        (self.tabs.borrow_mut()).restore(addresses, front, last.pinned, &groups);
        self.has_moved.set(true);
        self.is_changed.set(true);
        if is_free {
            self.show_front();
        }
    }

    /// Keeps where the person is. Returns when there is more to do.
    fn remember(&self) -> Option<Instant> {
        let mut memory = self.all.memory.borrow_mut();
        if self.has_moved.take() {
            let mut tabs = self.tabs.borrow_mut();
            let front = tabs.front().number;
            let mut session = Session::default();
            let groups = tabs.groups().to_vec();
            let mut in_group = None;
            for tab in tabs.iter_mut() {
                let url = match &tab.page {
                    Some(page) => page.url(),
                    None => tab.opened.clone(),
                };
                let title = tab.page.as_ref().and_then(WebView::page_title);
                let title = title.unwrap_or_default();
                // The title never comes later than the address.
                let is_page = tab.page.is_some() && !title.starts_with(FAILED);
                let is_kept = is_page && memory.settings.keeps_history && !memory.is_private();
                if let Some(url) = url.as_ref().filter(|_| is_kept) {
                    if tab.visited.as_ref() == Some(url) {
                        memory.history.call(url, &title);
                    } else {
                        let cause = tab.take_cause(url);
                        memory.history.visit(url, &title, now(), cause);
                        tab.visited = Some(url.clone());
                    }
                    memory.has_changed();
                }
                // Its first page may not have come yet, or only a file or nothing before it.
                let is_empty = |url: &&Url| tab.is_waiting && url.as_str() == "about:blank";
                let address = url.as_ref().filter(|url| !is_empty(url));
                let address = address.or(tab.opened.as_ref());
                if let Some(address) = address.and_then(places::to_keep) {
                    if tab.number == front {
                        session.front = session.addresses.len();
                    }
                    session.pinned += usize::from(tab.is_pinned);
                    let group = groups.iter().find(|group| tab.group == Some(group.number));
                    if let Some(group) = group {
                        let place = session.addresses.len();
                        let last = session.groups.last_mut();
                        // They stand side by side.
                        match last.filter(|_| in_group == tab.group) {
                            Some(last) => last.count += 1,
                            None => session.groups.push(Grouped {
                                name: group.name.clone(),
                                color: group.color,
                                is_folded: group.is_folded,
                                first: place,
                                count: 1,
                            }),
                        }
                    }
                    in_group = tab.group;
                    session.addresses.push(address);
                }
            }
            self.session.replace(session);
            let windows = self.all.windows().into_iter().rev();
            let mut all: Vec<_> = windows.map(|it| it.session.borrow().clone()).collect();
            all.retain(|window| !window.addresses.is_empty());
            memory.set_tabs(all);
        }
        memory.follow()
    }

    /// Shows the list of files, or takes it away.
    fn show_files(&self, page: Option<WebView>) {
        if self.may_list(Listed::Files) {
            let rows = self.file_rows();
            self.ask(Ask::files(self.next_ask(), page, rows, self.corner()));
        }
    }

    fn file_rows(&self) -> Vec<Row> {
        self.all
            .downloads
            .borrow()
            .iter()
            .rev()
            .map(file_row)
            .collect()
    }

    fn do_with_file(&self, number: u64, deed: Deed) {
        let mut downloads = self.all.downloads.borrow_mut();
        let path = match downloads.get(number).map(|file| &file.state) {
            Some(FileState::Saved(path)) => Some(path),
            _ => None,
        };
        match (deed, path) {
            (Deed::Open, Some(path)) => downloads::open(path),
            (Deed::Show, Some(path)) => downloads::show(path),
            (Deed::Stop, _) => {
                downloads.stop(number);
                // The file may be whole already, and wait for an answer.
                for window in self.all.windows() {
                    window.take_asks(|ask| ask.is_about(number));
                }
            }
            _ => {}
        }
    }

    /// The person wants to close the window or the browser, or to start it again for an update.
    fn finish(&self, mut closing: Closing) {
        // Others may close in the same moment.
        let windows = self.all.windows();
        if closing == Closing::Window && windows.iter().filter(|it| !it.is_over.get()).count() == 1
        {
            closing = Closing::Browser;
        }
        // A question about this window didn't say anything about the others.
        let counts = |asked| closing == Closing::Window || asked != Closing::Window;
        let was_asked = (self.asks.borrow().iter()).any(|ask| ask.closing().is_some_and(counts));
        let loses_files = match closing {
            Closing::Window => self.is_saving(),
            _ => self.all.is_saving(),
        };
        if was_asked || !loses_files {
            self.end(closing);
        } else {
            self.ask(Ask::close(self.next_ask(), closing));
        }
    }

    fn end(&self, closing: Closing) {
        match closing {
            Closing::Window => self.is_over.set(true),
            Closing::Browser => {
                for window in self.all.windows() {
                    window.is_over.set(true);
                }
            }
            Closing::Update => {
                if let Some(updates) = self.all.updates {
                    updates.start_again();
                    self.all.starts_again.set(true);
                }
                self.is_over.set(true);
            }
        }
    }

    /// Drops what the pages before asked.
    fn drop_old_asks(&self, page: &WebView) {
        let is_shown = |asker: &Asker| questions::is_shown(page.id(), asker);
        let were_open = self.take_asks(|ask| {
            // Nobody asked for the browser's own lists but the person.
            let is_over = |asker| !is_shown(asker);
            ask.page.as_ref() == Some(page) && ask.asker.as_ref().is_some_and(is_over)
        });
        if were_open && self.page().as_ref() == Some(page) {
            self.keep_calm();
        }
        if let Some(picking) = &mut *self.picking.borrow_mut()
            && picking.page == page.id()
            && !is_shown(&picking.asker)
        {
            picking.picker = None;
        }
    }

    /// Opens the system's window for choosing files.
    fn pick_files(&self, page: WebView, picker: FilePicker, asker: Asker) {
        // One at a time, and only for what the person looks at.
        let is_front = self.page().as_ref() == Some(&page) && self.has_keyboard();
        if self.picking.borrow().is_some() || !is_front || self.is_page_held() {
            return;
        }
        self.leave_full_screen();
        let site = address_of(&asker).site;
        let is_folder = picker.select_directory();
        let what = if is_folder {
            "Upload a folder"
        } else {
            "Upload files"
        };
        let mut dialog = rfd::AsyncFileDialog::new()
            .set_parent(&*self.window)
            .set_title(format!("{what} to {site}"));
        let kinds = picker.filter_patterns().iter().map(|kind| kind.0.as_str());
        let kinds = kinds.filter(|kind| is_file_kind(kind)).take(100);
        let kinds: Vec<_> = kinds.collect();
        if !kinds.is_empty() && !is_folder {
            dialog = dialog.add_filter("What the page asks for", &kinds);
            // macOS has only one list, where this isn't possible.
            if cfg!(not(target_os = "macos")) {
                dialog = dialog.add_filter("All files", &["*"]);
            }
        }
        let picked: Picked = if is_folder {
            let folder = dialog.pick_folder();
            Box::pin(async { Some(vec![folder.await?.path().into()]) })
        } else if picker.allow_select_multiple() {
            let files = dialog.pick_files();
            Box::pin(async {
                let files = files.await?;
                Some(files.iter().map(|file| file.path().into()).collect())
            })
        } else {
            let file = dialog.pick_file();
            Box::pin(async { Some(vec![file.await?.path().into()]) })
        };
        self.picking.replace(Some(Picking {
            page: page.id(),
            asker,
            picker: Some(picker),
            picked,
        }));
        self.look_for_files();
    }

    /// Hands over the files if the person has chosen them by now.
    fn look_for_files(&self) {
        let waker = Arc::new(self.all.waker.clone()).into();
        let mut context = std::task::Context::from_waker(&waker);
        let mut picking = self.picking.borrow_mut();
        let Some(open) = &mut *picking else { return };
        let Poll::Ready(paths) = open.picked.as_mut().poll(&mut context) else {
            return;
        };
        let done = picking.take();
        drop(picking);
        let Some(Picking {
            page,
            asker,
            picker: Some(mut picker),
            ..
        }) = done
        else {
            return;
        };
        let Some(paths) = paths else { return };
        picker.select(&paths);
        if !picker.select_directory() {
            return picker.submit();
        }
        let site = address_of(&asker).site;
        let name = paths.first().and_then(|path| path.file_name());
        let name = name.unwrap_or_default().to_string_lossy();
        let page = {
            let tabs = self.tabs.borrow();
            let mut pages = tabs.iter().filter_map(|tab| tab.page.as_ref());
            pages.find(|other| other.id() == page).cloned()
        };
        let Some(page) = page else { return };
        self.ask(Ask::folder(self.next_ask(), page, picker, &name, &site).by(asker));
    }

    /// Hears what has changed in the fields for logins, and does what comes of an answer of the vault.
    fn look_at_logins(&self) {
        let mut logins = self.all.logins.borrow_mut();
        let windows = self.all.windows();
        let pages = windows.iter().flat_map(|window| window.pages());
        if logins.look(pages) {
            self.all.show_changes();
        }
        if !logins.is_waiting() {
            return;
        }
        let front = self.page();
        let front = front.and_then(|page| Some((field_in(page.id())?, page)));
        let asks = (front.as_ref()).map(|(field, page)| logins::Page::new(page.id(), field));
        let then = logins.answered(asks.as_ref());
        if logins.is_waiting() {
            return;
        }
        drop(logins);
        // The person has to see what comes now, and a page shouldn't be able to tell whether anything
        // does.
        self.leave_full_screen();
        match (then, front) {
            (Some(logins::Then::Tell(text)), _) => self.tell(text.into(), LONG),
            (Some(logins::Then::Show(offers, more)), Some((field, page))) => {
                let button = self.bar.borrow().login_button();
                let number = self.next_ask();
                if let Some(asker) = questions::shown_page(page.id()) {
                    let list = Ask::logins(number, page, field, &offers, more, button);
                    self.ask(list.by(asker));
                }
            }
            (Some(logins::Then::Fill(field, login)), Some((_, page))) => {
                let is_new = login.is_new;
                let is_filled = fill(page.id(), &field, login);
                if is_new {
                    let text = match is_filled {
                        true => logins::FILLED_IN,
                        false => logins::NOT_FILLED_IN,
                    };
                    self.tell(text.into(), LONG);
                }
            }
            _ => {}
        }
    }

    /// The person wants a new password for this field.
    fn make_up_password(&self, page: &WebView, field: LoginField) {
        if let Some(longest) = field.places.longest_new {
            let page = logins::Page::new(page.id(), &field);
            self.all.logins.borrow_mut().make_up(page, field, longest);
        }
    }

    /// Asks the vault for the passkey that a page wants, and tells the person if there is none.
    fn look_at_passkeys(&self) {
        let front = self.page();
        let is_seen = |tab, asker: &Asker| {
            front.as_ref().is_some_and(|page| page.id() == tab) && questions::is_shown(tab, asker)
        };
        let is_busy = self.shown_question();
        let was_waiting = self.waits_for_vault();
        let refusal = self.all.passkeys.borrow_mut().look(is_busy, is_seen);
        let waits = self.waits_for_vault();
        if waits && !was_waiting {
            // As for the vault's window and for a refusal, which only one of them would do in time.
            self.close_lists();
            self.leave_full_screen();
        }
        if waits != was_waiting {
            self.notice
                .borrow_mut()
                .take_if(|(text, _)| text.starts_with(VAULT_ASKS));
            self.is_changed.set(true);
        }
        if let Some(mut refusal) = refusal {
            if self.is_private() {
                refusal.title = "Private windows have no passkeys".into();
                refusal.text = "You can use them in your other windows.";
            }
            self.ask(Ask::no_passkey(self.next_ask(), refusal));
        }
    }

    /// Tells the person why the page in front didn't open, if that's because it may be dangerous.
    fn warn(&self) {
        let front = self.page();
        // The tab can have gone elsewhere meanwhile.
        let is_over = |ask: &Ask| {
            let is_gone = |page: &WebView| DANGERS.found(page.id()).is_none();
            ask.is_about_danger() && ask.page.as_ref().is_some_and(is_gone)
        };
        let was_shown = (self.asks.borrow().iter()).any(|ask| is_over(ask) && ask.page == front);
        self.take_asks(is_over);
        if was_shown {
            self.keep_calm();
        }
        let Some(page) = front else { return };
        let Some(danger) = DANGERS.found(page.id()) else {
            return;
        };
        let has_failed = (page.page_title()).is_some_and(|title| title.starts_with(FAILED));
        let is_asked =
            (self.asks.borrow().iter()).any(|ask| ask.is_about_danger() && ask.fits(Some(&page)));
        // The page before can still be there.
        if has_failed
            && !is_asked
            && let Some(site) = website(&format!("https://{}", danger.host))
        {
            self.ask(Ask::danger(self.next_ask(), page, danger, &site));
        }
    }

    /// Goes back to where the person came from, or to an empty tab.
    fn leave_danger(self: &Rc<Self>) {
        if self.page().is_some_and(|page| page.can_go_back()) {
            return self.carry_out(Order::Back);
        }
        let number = self.tabs.borrow().front().number;
        self.carry_out(Order::NewTab);
        self.close(number);
    }

    /// Asks the person what a website may do, and passes on what those with permission have to say.
    fn look_at_permissions(&self) {
        if let Some(asked) = permissions::ASKED.take() {
            let is_seen = |page: &WebView| {
                page.id() == asked.tab && questions::is_shown(asked.tab, &asked.asker)
            };
            // The system may keep what it has shown, so private windows have no notifications.
            let is_kept =
                self.is_private() && asked.permissions.contains(&Permission::Notifications);
            if let Some(page) = self.page().filter(is_seen)
                && !is_kept
                && !self.shown_question()
                && let Some(site) = website(&asked.origin)
            {
                let ask = Ask::permission(self.next_ask(), page, asked, &site);
                self.ask(ask);
            }
        }
        for wish in permissions::take_position_wishes() {
            self.all.finder.find(wish);
        }
        for note in permissions::take_notes() {
            if let Some(site) = website(&note.origin) {
                self.all.notes.show(site, note);
            }
        }
        for news in self.all.notes.news() {
            match news {
                News::Clicked(tab) => {
                    if let Some(window) = self.all.window_of(tab) {
                        if let Some(number) = window.number_of(tab) {
                            window.go_to(|tabs| tabs.show(number));
                        }
                        window.come_to_front();
                    }
                }
                News::NotShown(text) => self.tell(text, LONG),
            }
        }
    }

    fn permit(&self, asked: Asked, is_allowed: bool) {
        let mut settings = self.all.memory.borrow().settings.clone();
        for permission in asked.permissions {
            settings.permit(asked.origin.clone(), permission, is_allowed);
        }
        // The page can use it as soon as it has the answer.
        self.set(settings);
        asked.answer.send(is_allowed);
    }

    /// Shows the calendar for a field that the person has clicked on.
    fn look_at_dates(&self) {
        let Some(asked) = dates::ASKED.take() else {
            return;
        };
        let is_seen =
            |page: &WebView| page.id() == asked.tab && questions::is_shown(asked.tab, &asked.asker);
        let Some(page) = self.page().filter(is_seen) else {
            return;
        };
        let scale = self.window.scale_factor() as f32;
        let field = self.field.borrow();
        let field = field
            .as_ref()
            .filter(|field| field.id.pipeline_id == asked.page)
            .filter(|field| questions::is_shown(asked.tab, &field.asker));
        let at_point = |x: f32, y: f32| {
            let point = egui::pos2(x, y) / scale;
            egui::Rect::from_min_max(point, point)
        };
        let press = asked.press;
        let at_press = press.map(|it| at_point(it.x, it.y + self.bar_height() as f32));
        let at_field = field.map(|field| asks::in_window(field.place, self.bar_height(), scale));
        let beside = if asked.is_in_frame() {
            // Its field can be much larger than what can be seen of it, or not be there at all. The
            // calendar mustn't look as if it belonged to a field of the page around it.
            at_press.or(at_field)
        } else {
            let pointer = self.pointer.get();
            at_field
                .or(at_press)
                .or(Some(at_point(pointer.x, pointer.y)))
        };
        let Some(beside) = beside else { return };
        let id = field.map(|field| field.id);
        self.ask(Ask::date(self.next_ask(), page, id, asked, beside));
    }

    /// Tells the page about the files that the person drags over it, and gives it those that they let
    /// go of there. Returns when it has to do so next.
    fn follow_files(&self) -> Option<Instant> {
        if let Some(file) = self.unwanted.take() {
            self.open_file(&file);
        }
        let mut open = self.drag.borrow_mut();
        let drag = open.as_mut()?;
        let is_dropped = !drag.dropped.is_empty();
        if !is_dropped && Instant::now() < drag.next {
            return Some(drag.next);
        }
        drag.next = Instant::now() + drag::STEP;
        if let Some(place) = drag.place(&self.window) {
            self.pointer
                .set(DevicePoint::new(place.x as f32, place.y as f32));
        }
        let part = self.part_under_pointer();
        let is_free = !self.is_asked()
            && !self.is_page_held()
            && !self.is_calm()
            && !self.all.vault.is_asking()
            && self.printing.borrow().is_none();
        let page = self.page().filter(|_| part == Part::Page && is_free);
        if drag.page != page {
            if let Some(last) = &drag.page {
                last.evaluate_javascript(LEAVE, |_| {});
            }
            drag.page = page.clone();
        }
        let place = page.as_ref().map(|page| {
            let place = self.point_in_page() / page.device_pixels_per_css_pixel();
            format!(
                "document.servoDragFiles({}, {}, {is_dropped})",
                place.x, place.y
            )
        });
        if !is_dropped {
            if let (Some(page), Some(script)) = (page, place)
                && !drag.is_busy.replace(true)
            {
                let is_busy = drag.is_busy.clone();
                page.evaluate_javascript(script, move |_| is_busy.set(false));
            }
            return Some(drag.next);
        }

        let mut files = std::mem::take(&mut drag.dropped);
        open.take();
        drop(open);
        if !is_free {
            return None;
        }
        files.retain(|file| !file.is_dir());
        let Some(first) = files.first().cloned() else {
            self.tell("Folders can't be dropped here so far.".into(), LONG);
            return None;
        };
        let (Some(page), Some(script)) = (page, place) else {
            self.open_file(&first);
            return None;
        };
        questions::drop_files(page.id(), files);
        let this = self.this.clone();
        page.evaluate_javascript(script, move |is_taken| {
            if is_taken != Ok(JSValue::Boolean(true))
                && let Some(this) = this.upgrade()
            {
                questions::take_back_files();
                this.unwanted.replace(Some(first));
                this.all.waker.wake();
            }
        });
        None
    }

    fn load_beside(&self, url: Url, cause: Cause) {
        self.tabs.borrow_mut().open();
        self.show_front();
        self.load(url, cause);
    }

    /// Opens a file of the person's in a new tab, because what they've begun in this one would be
    /// lost.
    fn open_file(&self, file: &Path) {
        let search = Search::default();
        match (file.to_str()).and_then(|file| policy::destination(file, search)) {
            Some(url) => self.load_beside(url, Cause::Person),
            None => self.tell("This file can't be opened.".into(), LONG),
        }
    }

    /// Says to the system whether an input method can be used now, and where its list belongs.
    fn follow_field(&self) {
        let page = self.page();
        let writes = if self.bar.borrow().has_keyboard() {
            Writes::Browser
        } else if self.is_asked() {
            if self.look_at_ask(|ask| ask.what.has_fields()) == Some(true) {
                Writes::Browser
            } else {
                Writes::Nobody
            }
        } else {
            match &*self.field.borrow() {
                Some(field)
                    if page.is_some_and(|page| questions::is_shown(page.id(), &field.asker)) =>
                {
                    Writes::Page(field.place)
                }
                _ => Writes::Nobody,
            }
        };
        if self.writes.replace(writes) == writes {
            return;
        }
        self.window.set_ime_allowed(writes != Writes::Nobody);
        if let Writes::Page(place) = writes {
            let top = place.min.y.saturating_add(self.bar_height() as i32);
            // The page may say anything here.
            let size = |from: i32, to: i32| to.saturating_sub(from).max(1) as u32;
            let size = PhysicalSize::new(
                size(place.min.x, place.max.x),
                size(place.min.y, place.max.y),
            );
            self.window
                .set_ime_cursor_area(PhysicalPosition::new(place.min.x, top), size);
        } else {
            self.composer.borrow_mut().leave();
        }
    }

    fn hear_input_method(self: &Rc<Self>, whole: &WindowEvent, event: &Ime) {
        if !matches!(self.writes.get(), Writes::Page(_)) {
            return if self.is_asked() && !self.bar.borrow().has_keyboard() {
                self.hear_over(whole)
            } else {
                self.hear_bar(whole)
            };
        }
        let events = self.composer.borrow_mut().hear(event);
        for event in events {
            self.page_input(InputEvent::Ime(event));
        }
    }

    /// Closes a list or a menu, as after a click somewhere else.
    fn close_lists(&self) -> bool {
        let mut lists: Vec<_> = {
            let mut asks = self.asks.borrow_mut();
            asks.extract_if(.., |ask| !ask.is_question()).collect()
        };
        let was_open = !lists.is_empty();
        for mut list in lists.drain(..) {
            let answer = list.what.leave();
            // Only what the person has written still has something to do then.
            match list.answer(answer) {
                Then::Do(Order::KeepMark(address, parts)) => self.keep_mark(&address, parts),
                Then::Do(Order::KeepGroup(group, name, color)) => {
                    self.keep_group(group, &name, color);
                }
                Then::Do(Order::RenameFolder(name, new)) => self.rename_folder(&name, &new),
                _ => {}
            }
        }
        if was_open {
            self.is_changed.set(true);
            self.draw_soon();
        }
        was_open
    }

    /// Works out what is over the page again, and does what comes of an answer.
    fn update_over(self: &Rc<Self>) {
        let front = self.page();
        let place = self.place_of_ask();
        let mut asks = self.asks.borrow_mut();
        let number = place.map(|place| asks[place].number);
        let mut over = self.over.borrow_mut();
        if self.shown_ask.replace(number) != number {
            over.change();
            if number.is_none() && self.part.get() == Part::Over {
                self.part.set(Part::Page);
                self.show_cursor(front.as_ref().map_or(Cursor::Default, WebView::cursor));
            }
        }
        let Some(place) = place else { return };
        match &mut asks[place].what {
            What::Files(files) => files.rows = self.file_rows(),
            What::Places(places) => self.fill_places(places),
            What::Settings(choices) => {
                choices.now = self.all.memory.borrow().settings.clone();
                choices.is_default = self.all.is_default.get();
                choices.site = self.site_in_front();
            }
            _ => {}
        }
        let (answer, moves) = over.update(&mut asks[place].what, self.room());
        drop(over);
        // These lists stay, because there can be more to do.
        if let Some(Answer::File(..) | Answer::Page(_) | Answer::Do(_)) = answer {
            drop(asks);
            match answer {
                Some(Answer::File(number, deed)) => self.do_with_file(number, deed),
                Some(Answer::Page(wish)) => self.do_with_place(wish),
                Some(Answer::Do(order)) => {
                    if !matches!(order, Order::Set(_)) {
                        self.close_lists();
                    }
                    self.carry_out(order);
                }
                _ => {}
            }
            self.is_changed.set(true);
            return self.draw_soon();
        }
        let answered = answer.map(|answer| (asks.remove(place), answer));
        drop(asks);
        if moves {
            self.go_on();
        }
        if let Some((ask, answer)) = answered {
            let page = ask.page.clone();
            match ask.answer(answer) {
                Then::Nothing => {}
                Then::MayAskAgain => self.answered.set(page.map(|page| page.id())),
                Then::OpenTab(url) => {
                    if policy::page_may_navigate_to(&url, None) {
                        self.load_behind(UrlRequest::new(url));
                    }
                }
                Then::OpenWindow(url) => {
                    if policy::page_may_navigate_to(&url, None) {
                        self.all.open_window(Start::Page(url));
                    }
                }
                Then::OpenPrivate(url) => self.open_private(Some(url)),
                Then::Fetch(url) => {
                    if let Some(page) = page {
                        self.fetch(&page, UrlRequest::new(url));
                    }
                }
                Then::Do(order) => self.carry_out(order),
                Then::FillLogin(field, id) => {
                    if let Some(page) = page {
                        let page = logins::Page::new(page.id(), &field);
                        self.all.logins.borrow_mut().fill(page, field, id);
                    }
                }
                Then::MakeUpPassword(field) => {
                    if let Some(page) = page {
                        self.make_up_password(&page, field);
                    }
                }
                Then::Print => self.print(false),
                Then::OpenAnyway(host) => {
                    DANGERS.accept(host);
                    self.carry_out(Order::Reload);
                }
                Then::Leave => self.leave_danger(),
                Then::Permit(asked, is_allowed) => self.permit(asked, is_allowed),
                Then::PermitForNow(asked) => permissions::allow_for_now(asked),
                Then::ForgetData(site) => self.forget_data(site),
                Then::Close(closing) => self.end(closing),
                Then::KeepWord(word) => {
                    let mut settings = self.all.memory.borrow().settings.clone();
                    settings.own_words.insert(word);
                    self.set(settings);
                }
                Then::KeepHistory(is_wanted) => self.all.memory.borrow_mut().go_on_with(is_wanted),
            }
            self.update_over();
        }
        self.draw_soon();
    }

    /// What the bar leaves free, in points of the window.
    fn room(&self) -> egui::Rect {
        let scale = self.window.scale_factor() as f32;
        let size = self.window.inner_size();
        let top = if self.is_bar_over_page() {
            let bar = self.bar.borrow();
            bar.height().min(bar.end())
        } else {
            self.bar_height()
        };
        egui::Rect::from_min_max(
            egui::pos2(0.0, top as f32 / scale),
            egui::pos2(size.width as f32 / scale, size.height as f32 / scale),
        )
    }

    /// What websites use while nobody sees the signs in the tabs. This window can also cover others.
    fn hidden_capture(&self) -> Option<Capture> {
        if self.bar_height() > 0 || (self.is_bar_over_page() && self.is_bar_out.get()) {
            return None;
        }
        let windows = self.all.windows();
        Capture::all(windows.iter().flat_map(|window| {
            let tabs = window.tabs.borrow();
            let pages = tabs.iter().filter_map(|tab| tab.page.as_ref());
            let captures = pages.filter_map(|page| capture_in(page.id()));
            captures.collect::<Vec<_>>()
        }))
    }

    /// The note that matters most now.
    fn current_note(&self) -> Option<(String, Spot)> {
        if let Some(job) = &*self.printing.borrow() {
            let text = format!("Getting sheet {} ready. Press Esc to cancel.", job.number());
            return Some((text, Spot::Top));
        }
        if let Some((text, _)) = &*self.notice.borrow() {
            return Some((text.clone(), Spot::Top));
        }
        if self.part.get() == Part::Bar
            && !self.is_asked()
            && let Some((name, tab)) = self.bar.borrow().hint()
        {
            let below = egui::pos2(tab.left(), self.room().top() - 12.0);
            return Some((name, Spot::At(below)));
        }
        let page = self.page()?;
        if self.is_asked() || self.part.get() != Part::Page {
            return None;
        }
        if let Some(tooltip) = &*self.tooltip.borrow()
            && tooltip.id.webview_id == page.id()
            && tooltip.is_shown
            && questions::is_under_mouse(tooltip.id)
        {
            let pointer = self.pointer.get();
            let at = egui::pos2(pointer.x, pointer.y) / self.window.scale_factor() as f32;
            return Some((tooltip.text.clone(), Spot::At(at)));
        }
        // Pages can put any text here, so it has to be an address.
        let link = Url::parse(&page.status_text()?).ok()?;
        Some((shown_text::link(&link), Spot::Corner))
    }

    /// Something moves, so there has to be another picture.
    fn go_on(&self) {
        if !self.moves.replace(true) {
            let waker = self.all.waker.clone();
            self.pace.observe(Box::new(move || waker.wake()));
        }
    }

    /// In pixels. Zero while a page has the whole window.
    fn bar_height(&self) -> u32 {
        if self.is_page_full.get() || self.is_bar_over_page() {
            0
        } else {
            self.bar.borrow().height()
        }
    }

    /// Something in front of the person has gone or come by itself.
    fn keep_calm(&self) {
        self.calm_until.set(Some(Instant::now() + CALM));
    }

    fn is_calm(&self) -> bool {
        let is_calm = |until: &Instant| Instant::now() < *until;
        self.calm_until.get().as_ref().is_some_and(is_calm)
    }

    /// The person does something in the page, so it can ask again and save another file.
    fn begin_deed(&self) {
        self.answered.set(None);
        self.tabs.borrow_mut().front_mut().begin_deed();
    }

    fn page_input(&self, event: InputEvent) -> Option<InputEventId> {
        // While a page is as large as paper, nobody can see what is where.
        let page =
            (self.page()).filter(|_| self.printing.borrow().is_none() && !self.is_page_held())?;
        Some(page.notify_input_event(event))
    }

    fn close(&self, number: u64) {
        let address = self.address_in(number);
        if self.drop_tab(number) {
            self.all.memory.borrow_mut().close(address.as_ref());
        } else {
            // It comes back with its window.
            self.finish(Closing::Window);
        }
    }

    /// Takes a tab away. False if it's the only one, which stays.
    fn drop_tab(&self, number: u64) -> bool {
        self.has_moved.set(true);
        if let Some(page) = self.page_in(number) {
            self.drop_all_asks(&page);
        }
        let mut was_dropped = false;
        self.go_to(|tabs| was_dropped = tabs.close(number));
        was_dropped
    }

    fn address_in(&self, number: u64) -> Option<Url> {
        let tabs = self.tabs.borrow();
        let tab = tabs.iter().find(|tab| tab.number == number);
        tab.and_then(address)
    }

    /// Whether the keys are down that make a shortcut out of a letter.
    fn is_command(&self) -> bool {
        let modifiers = self.modifiers.get();
        if cfg!(target_os = "macos") {
            modifiers.super_key()
        } else {
            // Control and Alt together write a letter on many keyboards.
            modifiers.control_key() && !modifiers.alt_key()
        }
    }

    /// Handles the browser's own shortcuts. Returns false for all other keys.
    fn handle_shortcut(self: &Rc<Self>, event: &KeyEvent) -> bool {
        let modifiers = self.modifiers.get();
        let (control, alt) = (modifiers.control_key(), modifiers.alt_key());
        let command = self.is_command();
        // These go from word to word on macOS.
        let moves_in_text = cfg!(target_os = "macos") && self.bar.borrow().has_keyboard();
        // Holding the keys down doesn't close one tab after the other.
        let is_first = !event.repeat;
        match &event.logical_key {
            Key::Named(NamedKey::Escape) if self.printing.borrow().is_some() => {
                self.end_print();
            }
            Key::Named(NamedKey::Escape) if self.is_page_full.get() => self.leave_full_screen(),
            Key::Named(NamedKey::Escape)
                if !self.bar.borrow().has_keyboard() && !self.is_asked() && self.is_loading() =>
            {
                self.carry_out(Order::Stop);
            }
            Key::Named(NamedKey::F11) if is_first => self.switch_window_full(),
            Key::Named(NamedKey::F11) => {}
            Key::Named(NamedKey::F5) if control || modifiers.shift_key() => self.reload_all(),
            Key::Named(NamedKey::F5) => self.carry_out(Order::Reload),
            Key::Named(NamedKey::F6) => self.edit_address(),
            Key::Named(NamedKey::F9) if is_first => self.carry_out(Order::Read),
            Key::Named(NamedKey::F3) if self.page().is_some() => {
                let by = if modifiers.shift_key() { -1 } else { 1 };
                self.bar.borrow_mut().step(by);
                self.is_changed.set(true);
                self.draw_soon();
            }
            Key::Named(NamedKey::ArrowLeft) if alt && !moves_in_text => self.carry_out(Order::Back),
            Key::Named(NamedKey::ArrowRight) if alt && !moves_in_text => {
                self.carry_out(Order::Forward)
            }
            Key::Named(NamedKey::Tab) if control && !alt => {
                let by = if modifiers.shift_key() { -1 } else { 1 };
                self.go_to(|tabs| tabs.step(by));
            }
            Key::Named(key @ (NamedKey::PageUp | NamedKey::PageDown)) if control && !alt => {
                let by = if *key == NamedKey::PageUp { -1 } else { 1 };
                if modifiers.shift_key() {
                    self.arrange(|tabs| tabs.shift(by));
                } else {
                    self.go_to(|tabs| tabs.step(by));
                }
            }
            Key::Character(text) if command => match &*text.to_lowercase() {
                "r" if modifiers.shift_key() => self.reload_all(),
                "r" => self.carry_out(Order::Reload),
                // The key with the plus often has this below it.
                "b" if is_first && modifiers.shift_key() => self.carry_out(Order::SwitchMarks),
                "+" | "=" => self.zoom(|zoom| next_zoom(zoom, true)),
                "-" => self.zoom(|zoom| next_zoom(zoom, false)),
                "0" => {
                    let usual = self.all.memory.borrow().settings.zoom();
                    self.zoom(|_| usual)
                }
                "," if is_first => self.carry_out(Order::ShowSettings),
                "l" if !modifiers.shift_key() => self.edit_address(),
                "l" if is_first => self.carry_out(Order::ShowVault),
                "t" if is_first && modifiers.shift_key() => self.carry_out(Order::Reopen),
                "a" if is_first && modifiers.shift_key() => self.carry_out(Order::ShowTabs),
                "n" if is_first && modifiers.shift_key() => self.carry_out(Order::OpenPrivate),
                "n" if is_first => self.carry_out(Order::OpenWindow),
                "t" if is_first => self.carry_out(Order::NewTab),
                "j" if is_first => self.carry_out(Order::ShowFiles),
                "w" if is_first => {
                    let number = self.tabs.borrow().front().number;
                    self.close(number);
                }
                key if is_first
                    && self.bar.borrow().has_keyboard()
                    && let Some(order) = self.late(key) =>
                {
                    self.carry_out(order)
                }
                "j" | "l" | "t" | "w" => {}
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

    /// What a letter does with the key for shortcuts, unless the page does something else with it.
    fn late(&self, letter: &str) -> Option<Order> {
        // On a Mac, the system hides the window with H.
        let history = if cfg!(target_os = "macos") { "y" } else { "h" };
        match (letter, self.modifiers.get().shift_key()) {
            ("s", _) => Some(Order::Save),
            ("u", false) => Some(Order::ShowSource),
            ("p", _) => Some(Order::Print),
            ("f", _) => Some(Order::Search),
            ("d", false) => Some(Order::Mark),
            ("o", true) => Some(Order::ShowBookmarks),
            (letter, false) if letter == history => Some(Order::ShowHistory),
            _ => None,
        }
    }

    fn draw_soon(&self) {
        if self.is_hidden.get() {
            self.has_hidden_frame.set(true);
        } else {
            self.window.request_redraw();
        }
    }

    fn is_loading(&self) -> bool {
        shown_tab(self.tabs.borrow().front()).is_loading
    }

    fn edit_address(&self) {
        self.leave_full_screen();
        self.close_lists();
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
        let front = self.page().map(|page| page.id());
        if event.state == ElementState::Released {
            let was_for = self.keys_in_page.borrow_mut().remove(&key);
            if self.keys.borrow_mut().remove(&key) {
                if self.is_asked() {
                    self.hear_over(whole);
                }
                if self.has_start() {
                    self.hear_start(whole);
                }
                return self.hear_bar(whole);
            }
            if was_for != front {
                return;
            }
        } else {
            let is_shortcut = self.handle_shortcut(event);
            let is_for_start = !is_shortcut && self.has_start() && !self.is_asked();
            if is_for_start && self.goes_to_start(&event.logical_key) {
                self.keys.borrow_mut().insert(key);
                return self.hear_start(whole);
            }
            let mut bar = self.bar.borrow_mut();
            if is_for_start && !bar.has_keyboard() {
                bar.edit("");
            }
            let has_bar = bar.has_keyboard();
            drop(bar);
            let is_asked = !has_bar && !is_shortcut && self.is_asked();
            let is_held = !has_bar && !is_shortcut && self.is_page_held();
            // It went down for the page.
            if (is_asked || is_held) && marked.repeat && !self.keys.borrow().contains(&key) {
                return;
            }
            if !marked.repeat {
                self.keys.borrow_mut().remove(&key);
                if !is_asked && is_held {
                    self.say_vault_asks();
                }
            }
            if is_shortcut || has_bar || is_asked || is_held || self.is_calm() {
                self.keys.borrow_mut().insert(key);
            }
            if is_shortcut {
                return self.update_bar();
            }
            if has_bar {
                return self.hear_bar(whole);
            }
            if is_asked {
                return self.hear_over(whole);
            }
            // It went down for the bar, and has been held down since then.
            if self.keys.borrow().contains(&key) {
                return;
            }
            if let Some(page) = front {
                self.keys_in_page.borrow_mut().insert(key, page);
            }
        }
        let is_choice = matches!(
            event.logical_key,
            Key::Named(NamedKey::Enter | NamedKey::Space)
        );
        let order = match &event.logical_key {
            Key::Character(text) => self.late(&text.to_lowercase()),
            _ => None,
        };
        let is_new = event.state == ElementState::Pressed && !marked.repeat;
        let is_order = is_new && self.is_command();
        // An editor may save a file with the key for that.
        if is_new && is_choice || is_order && matches!(order, Some(Order::Save)) {
            self.tabs.borrow_mut().front_mut().begin_deed();
        }
        let event = input::keyboard_event(&marked, self.modifiers.get());
        let sent = self.page_input(InputEvent::Keyboard(event));
        if let Some(order) = order.filter(|_| is_order) {
            self.asked_to.replace(sent.zip(Some(order)));
        }
    }

    /// Whether the tab in front is an empty one.
    fn has_start(&self) -> bool {
        self.page().is_none()
    }

    /// Whether a key is for the websites in an empty tab. The arrow down leads there from an empty
    /// address, and everything that they have no use for leads back.
    fn goes_to_start(&self, key: &Key) -> bool {
        let mut start = self.start.borrow_mut();
        let mut bar = self.bar.borrow_mut();
        if start.has_keyboard() && !bar.has_keyboard() {
            let stays = matches!(
                key,
                Key::Named(
                    NamedKey::ArrowDown
                        | NamedKey::ArrowLeft
                        | NamedKey::ArrowRight
                        | NamedKey::ArrowUp
                        | NamedKey::Tab
                        | NamedKey::Enter
                        | NamedKey::Space
                        | NamedKey::Shift
                        | NamedKey::Control
                        | NamedKey::Super
                )
            );
            if !stays {
                start.leave();
            }
            return stays;
        }
        let enters =
            *key == Key::Named(NamedKey::ArrowDown) && bar.has_empty_address() && start.enter();
        if enters {
            bar.leave();
        }
        enters
    }

    fn hear_start(self: &Rc<Self>, event: &WindowEvent) {
        self.start.borrow_mut().hear(event);
        self.update_start();
        self.draw_soon();
    }

    fn update_start(self: &Rc<Self>) {
        if !self.has_start() {
            return;
        }
        let state = {
            let memory = self.all.memory.borrow();
            let settings = &memory.settings;
            start::State {
                tab: self.tabs.borrow().front().number,
                versions: [
                    memory.history.version,
                    memory.bookmarks.version,
                    memory.folders.version,
                ],
                is_ready: memory.is_ready(),
                has_bar: settings.shows_bookmarks,
                shows_most_visited: settings.shows_most_visited,
                not_at_start: settings.not_at_start.clone(),
            }
        };
        let mut start = self.start.borrow_mut();
        if start.has_keyboard() && self.bar.borrow().has_keyboard() {
            start.leave();
        }
        let (answer, moves) = start.update(state, self.room(), || self.fill_start());
        drop(start);
        if moves {
            self.go_on();
        }
        match answer {
            Some(Answer::Page(Wish::Remove(address))) => {
                let mut settings = self.all.memory.borrow().settings.clone();
                settings.not_at_start.insert(places::site(&address));
                self.set(settings);
            }
            Some(Answer::Page(wish)) => self.do_with_place(wish),
            _ => {}
        }
    }

    fn fill_start(&self) -> over::Start {
        const MOST: usize = 8;
        let memory = self.all.memory.borrow();
        if memory.is_private() {
            return over::Start {
                hint: Some(PRIVATE_START),
                ..over::Start::default()
            };
        }
        // There's little room, and which website it is matters most.
        let website = |place: &Place| {
            let url = Url::parse(&place.address).ok()?;
            let is_site = matches!(url.scheme(), "http" | "https");
            is_site.then(|| url.join("/").ok()).flatten()
        };
        let page = |place: &Place| over::Page {
            address: place.address.clone(),
            link: website(place).map_or_else(|| link(place), |url| shown_text::link(&url)),
            title: shown_text::clean(&place.title, 100),
            about: String::new(),
        };
        let settings = &memory.settings;
        let visited = if settings.shows_most_visited {
            places::most_visited(&memory.history, &settings.not_at_start, MOST, now())
        } else {
            Vec::new()
        };
        // The bar has them already.
        let sorted = if settings.shows_bookmarks {
            Sorted::default()
        } else {
            memory.folders.sort(&memory.bookmarks)
        };
        let in_folders = sorted.folders.into_iter().flat_map(|(_, places)| places);
        let mut marked: Vec<_> = sorted.others.into_iter().chain(in_folders).collect();
        // Those from a file never take the place of the person's own.
        marked.sort_by_key(|place| place.visits == 0);
        let marked: Vec<_> = marked.into_iter().take(MOST).map(page).collect();
        let is_empty = visited.is_empty() && marked.is_empty();
        let has_hint = is_empty && memory.is_ready() && settings.shows_most_visited;
        over::Start {
            visited: visited.iter().map(page).collect(),
            marked,
            hint: (has_hint && settings.keeps_history).then_some(EMPTY_START),
            gets_keyboard: false,
        }
    }

    fn hear_over(self: &Rc<Self>, event: &WindowEvent) {
        self.over.borrow_mut().hear(event);
        self.update_over();
        self.follow_field();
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
        if moves {
            self.go_on();
        }
        // The strip for a search takes room from the page.
        if self.laid_out.get() != self.bar_height() {
            self.resize();
        }
        self.draw_soon();
    }

    fn shown(&self) -> Shown {
        let tabs = self.tabs.borrow();
        let front = tabs.front();
        let page = front.page.as_ref();
        let field = page.filter(|_| self.all.vault.is_there());
        let places = field.and_then(|page| Some(field_in(page.id())?.places));
        let places = places.unwrap_or_default();
        let downloads = self.all.downloads.borrow();
        Shown {
            tabs: tabs.iter().map(shown_tab).collect(),
            groups: tabs.groups().to_vec(),
            front: front.number,
            address: address(front),
            connection: connection(front),
            blocked: page.and_then(|page| BLOCKING.count(page.id(), &page.url()?)),
            can_go_back: page.is_some_and(WebView::can_go_back),
            can_go_forward: page.is_some_and(WebView::can_go_forward),
            has_vault: self.all.vault.is_there(),
            is_private: self.is_private(),
            // It would come back as another window.
            has_update: !self.is_private() && self.all.updates.is_some_and(Updates::is_ready),
            keeps_tabs: self.all.memory.borrow().works(),
            can_fill: places.has_saved,
            can_make_up: places.longest_new.is_some(),
            can_save: page.is_some_and(|page| self.all.logins.borrow().can_save(page.id())),
            has_files: downloads.iter().next().is_some(),
            arriving: downloads.part(),
            found: self.found.get(),
            is_away: self.is_bar_over_page()
                && !self.is_bar_out.get()
                && self.open_list().is_none()
                && !self.shown_question(),
            is_marked: page
                .and_then(WebView::url)
                .filter(|_| !self.is_private())
                .and_then(|url| {
                    let is_marked = self.all.memory.borrow().bookmarks.has(&url);
                    places::whole(&url).map(|_| is_marked)
                }),
            marks: self.marks(),
            suggested: self.suggested.borrow().clone(),
        }
    }

    /// Moves the pointer, and tells the part that it has left.
    fn move_pointer(self: &Rc<Self>, whole: &WindowEvent, to: DevicePoint) {
        self.pointer.set(to);
        let last = self.part.get();
        if self.buttons_down.get() == 0 {
            let edge = (2.0 * self.window.scale_factor()) as u32;
            let edge = edge.max(self.bar.borrow().end());
            self.let_bar_out(self.is_bar_over_page() && to.y < edge as f32);
            self.part.set(self.part_under_pointer());
        }
        let part = self.part.get();
        if last != part
            && let WindowEvent::CursorMoved { device_id, .. } = *whole
        {
            let left = WindowEvent::CursorLeft { device_id };
            match last {
                Part::Bar => self.hear_bar(&left),
                Part::Over => self.hear_over(&left),
                Part::Start => self.hear_start(&left),
                Part::Page => {
                    let event = MouseLeftViewportEvent::default();
                    self.page_input(InputEvent::MouseLeftViewport(event));
                }
            }
        }
        match part {
            Part::Bar => self.hear_bar(whole),
            Part::Over => self.hear_over(whole),
            Part::Start => self.hear_start(whole),
            Part::Page => {
                if last != part {
                    let page = self.page();
                    self.show_cursor(page.as_ref().map_or(Cursor::Default, WebView::cursor));
                }
                if !self.is_asked() {
                    let event = MouseMoveEvent::new(self.point_in_page().into());
                    self.page_input(InputEvent::MouseMove(event));
                }
            }
        }
    }

    fn let_bar_out(&self, is_out: bool) {
        if self.is_bar_out.replace(is_out) != is_out {
            self.is_changed.set(true);
            self.draw_soon();
        }
    }

    fn press_mouse(
        self: &Rc<Self>,
        whole: &WindowEvent,
        action: MouseButtonAction,
        button: MouseButton,
    ) {
        let is_down = action == MouseButtonAction::Down;
        let was_for = self.buttons_in_page.borrow_mut().remove(&button);
        let mut part = self.part.get();
        if is_down {
            let list = self.open_list().filter(|_| part == Part::Bar);
            self.closed_list.set(list);
        }
        if is_down && part != Part::Over && self.close_lists() {
            // The click was for closing it, but another menu may come in its place.
            if matches!(part, Part::Page | Part::Start) && button != MouseButton::Secondary {
                return;
            }
            part = self.part.get();
        }
        match part {
            Part::Bar => {
                self.hear_bar(whole);
                if !is_down {
                    self.closed_list.set(None);
                }
            }
            Part::Over => self.hear_over(whole),
            Part::Start => {
                if is_down {
                    self.bar.borrow_mut().leave();
                    self.update_bar();
                }
                // The page that was there may have closed itself under the mouse.
                if !self.is_asked() && !(is_down && self.is_calm()) {
                    self.hear_start(whole);
                }
            }
            Part::Page => {
                if is_down {
                    self.bar.borrow_mut().leave();
                    self.update_bar();
                    self.last_button.set(Some(button));
                }
                let front = self.page().map(|page| page.id());
                if is_down && !self.is_asked() && self.is_page_held() {
                    self.say_vault_asks();
                    self.all.vault.raise_question();
                }
                if self.is_asked()
                    || self.is_page_held()
                    || (is_down && self.is_calm())
                    || (!is_down && was_for != front)
                {
                    return;
                }
                if is_down {
                    if let Some(page) = front {
                        self.buttons_in_page.borrow_mut().insert(button, page);
                    }
                    self.begin_deed();
                    self.end_word();
                }
                let at = self.point_in_page().into();
                let event = MouseButtonEvent::new(action, button, at);
                self.page_input(InputEvent::MouseButton(event));
            }
        }
    }

    fn turn_wheel(self: &Rc<Self>, whole: &WindowEvent, delta: servo::WheelDelta) {
        let modifiers = self.modifiers.get();
        match self.part.get() {
            Part::Bar => self.hear_bar(whole),
            Part::Over => self.hear_over(whole),
            Part::Start => {
                self.close_lists();
            }
            Part::Page if modifiers.control_key() => {
                // A touchpad sends many small movements.
                let turned = self.turned.get() + delta.y;
                let steps = (turned / input::PIXELS_PER_LINE).trunc();
                self.turned.set(turned - steps * input::PIXELS_PER_LINE);
                for _ in 0..steps.abs().min(ZOOMS.len() as f64) as usize {
                    self.zoom(|zoom| next_zoom(zoom, steps > 0.0));
                }
            }
            Part::Page => {
                self.close_lists();
                if !self.is_asked() {
                    let at = self.point_in_page().into();
                    let event = WheelEvent::new(delta, at, input::modifiers(modifiers));
                    self.page_input(InputEvent::Wheel(event));
                }
            }
        }
    }

    fn part_under_pointer(&self) -> Part {
        let pointer = self.pointer.get();
        if self.is_asked() && (self.over.borrow()).contains(egui::pos2(pointer.x, pointer.y)) {
            Part::Over
        } else if !self.is_page_full.get() && pointer.y < self.bar.borrow().end() as f32 {
            Part::Bar
        } else if self.has_start()
            && (self.start.borrow()).contains(egui::pos2(pointer.x, pointer.y))
        {
            Part::Start
        } else {
            Part::Page
        }
    }

    fn point_in_page(&self) -> DevicePoint {
        let point = self.pointer.get();
        DevicePoint::new(point.x, point.y - self.bar_height() as f32)
    }

    fn show_cursor(&self, cursor: Cursor) {
        if self.part.get() == Part::Page {
            self.window.set_cursor_visible(cursor != Cursor::None);
            self.window.set_cursor(input::cursor_icon(cursor));
        }
    }

    fn resize(&self) {
        self.laid_out.set(self.bar_height());
        let size = self.window.inner_size();
        if size.width > 0 && !frame::is_large(&self.window) {
            let scale = self.window.scale_factor();
            self.size.set(size.to_logical(scale));
        }
        let (width, height) = (size.width.max(1), size.height.max(1));
        self.window_context.resize(PhysicalSize::new(width, height));
        self.is_changed.set(true);
        self.draw_soon();
        if self.printing.borrow().is_some() {
            // The page is as large as the paper, and gets this size at the end.
            return;
        }
        let size = page_size(size, self.bar_height());
        // One of them changes the size for all.
        match self.any_page() {
            Some(page) => page.resize(size),
            None => {
                let _ = self.window_context.make_current();
                self.page_context.resize(size);
            }
        }
    }

    fn draw(self: &Rc<Self>) {
        if self.is_changed.get() {
            self.update_bar();
            self.update_over();
            self.follow_field();
        }
        self.update_start();
        if let Some(page) = self.any_page() {
            page.paint();
        }
        self.note
            .borrow_mut()
            .show(self.current_note(), self.room());
        let capture = self.hidden_capture().map(Spot::Sign);
        let capture = capture.map(|sign| (String::new(), sign));
        self.capture_sign.borrow_mut().show(capture, self.room());
        let page = self.page().filter(|_| self.printing.borrow().is_none());
        let copy = page.and_then(|_| self.page_context.render_to_parent_callback());
        let window = &self.window_context;
        let _ = window.make_current();
        window.prepare_for_rendering();
        let size = window.size();
        let bar_height = self.bar_height();
        let is_empty = copy.is_none();
        if let Some(copy) = copy {
            // OpenGL counts rows from the bottom.
            let height = size.height.saturating_sub(bar_height);
            let below = Size2D::new(size.width, height).to_i32();
            copy(&window.glow_gl_api(), Rect::new(Point2D::zero(), below));
        }
        // After the page, because a part of it can be over the page.
        if !self.is_page_full.get() {
            self.bar.borrow_mut().draw(size, is_empty);
            if is_empty && self.has_start() {
                let end = self.bar.borrow().end();
                self.start.borrow_mut().draw(size, end);
            }
        }
        // A page decides where its lists open, and could cover the note about the whole screen with one.
        // Everywhere else, a question matters more, and its title says who asks.
        let is_note_last =
            self.is_page_full.get() || self.is_bar_over_page() && !self.shown_question();
        let mut moves = !is_note_last && self.note.borrow_mut().draw(size);
        let over = self.look_at_ask(|ask| self.over.borrow_mut().draw(size, &ask.what));
        moves |= over.unwrap_or(false);
        moves |= is_note_last && self.note.borrow_mut().draw(size);
        moves |= self.capture_sign.borrow_mut().draw(size);
        window.present();
        if moves {
            self.go_on();
        }
    }

    /// Looks at what comes for all windows, while the person uses this one.
    fn look_at_all(&self) {
        self.look_at_logins();
        self.look_at_passkeys();
        self.look_at_forgotten();
        self.look_at_visits();
        self.look_at_default();
        self.look_at_dates();
        self.look_at_permissions();
        if self.all.memory.borrow_mut().look() {
            self.tell(NOT_WRITTEN.into(), LONG * 3);
        }
        let found = self.all.memory.borrow_mut().load();
        // Before that, nobody knows whether the person wants it.
        if self.all.memory.borrow().is_ready() {
            DANGERS.switch(self.all.memory.borrow().settings.warns);
        }
        if let Some(last) = found {
            for window in self.all.windows() {
                window.follow_settings(&Settings::default());
            }
            self.bring_back(last, true, false);
            if self.all.memory.borrow().has_lost_settings() {
                self.ask(Ask::lost_settings(self.next_ask()));
            }
        }
        // It waits until the disk has been read.
        self.look_at_import();
    }

    /// `has_asked` says whether the vault may have asked the person since the last time.
    fn go_on_with(&self, has_asked: bool) {
        // Otherwise the next page could look like the whole browser, or this one like the vault once
        // that has its answer.
        let page = self.page();
        if has_asked || !page.is_some_and(|page| questions::is_filling(page.id())) {
            self.leave_full_screen();
        }
        self.look_for_files();
        self.start_search();
        self.go_on_printing();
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
            let title = self.page().as_ref().and_then(WebView::page_title);
            let url = address(self.tabs.borrow().front());
            let mut title = shown_text::window_title(url.as_ref(), title.as_deref());
            if self.is_private() {
                title += " (private)";
            }
            if *self.title.borrow() != title {
                self.window.set_title(&title);
                self.title.replace(title);
            }
            self.name_site();
            self.draw_soon();
        }
    }
}

fn file_row(file: &Download) -> Row {
    Row {
        number: file.number,
        name: file.name.clone(),
        about: file.about(),
        part: file.part(),
        is_arriving: file.is_arriving(),
        is_saved: matches!(file.state, FileState::Saved(_)),
        is_program: file.is_program,
    }
}

/// Pages choose these, and they end up in what each system's window for files understands.
fn is_file_kind(kind: &str) -> bool {
    (1..=20).contains(&kind.len()) && kind.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn window_theme(theme: Theme) -> winit::window::Theme {
    match theme {
        Theme::Dark => winit::window::Theme::Dark,
        Theme::Light => winit::window::Theme::Light,
    }
}

fn next_zoom(zoom: f32, is_larger: bool) -> f32 {
    let is_other = |step: &&f32| (**step - zoom).abs() > 0.01;
    let mut steps = ZOOMS.iter().filter(is_other);
    let next = if is_larger {
        steps.find(|step| **step > zoom)
    } else {
        steps.rfind(|step| **step < zoom)
    };
    next.copied().unwrap_or(zoom)
}

/// The room below the bar, but at least one pixel.
fn page_size(window: PhysicalSize<u32>, bar: u32) -> PhysicalSize<u32> {
    let height = window.height.saturating_sub(bar);
    PhysicalSize::new(window.width.max(1), height.max(1))
}

/// The registrable domain that the data of a page belongs to.
fn registered(url: &Url) -> Option<String> {
    let host = registered_domain_name(&url.clone().into())?;
    Some(host.to_string())
}

/// The address of a place as the person sees it.
fn link(place: &Place) -> String {
    let url = Url::parse(&place.address);
    url.map_or(String::new(), |url| shown_text::link(&url))
}

/// What the menu of a tab says to put it in this group.
fn join_line(group: &Group) -> String {
    if group.name.is_empty() {
        let (color, _) = GROUP_COLORS[group.color % GROUP_COLORS.len()];
        format!("Add to the {} group", color.to_lowercase())
    } else {
        format!("Add to \"{}\"", group.name)
    }
}

fn mark(place: &Place) -> Mark {
    let title = shown_text::clean(&place.title, 100);
    Mark {
        name: if title.is_empty() { link(place) } else { title },
        address: Some(place.address.clone()),
    }
}

/// Whose page is in a tab. Before the first page has come, nothing of any page can be seen, so it's
/// where the person wants to go. After that, it only changes together with the page.
///
/// A tab that a page has opened can have no address, but the page can write into it. Then it mustn't
/// look like an empty tab of the browser.
fn address(tab: &Tab<WebView>) -> Option<Url> {
    let page = tab.page.as_ref();
    page.and_then(WebView::url)
        .or_else(|| tab.opened.clone())
        .or_else(|| page.and_then(|_| Url::parse("about:blank").ok()))
}

/// Who a question comes from.
fn address_of(asker: &Asker) -> Address {
    match &asker.address {
        Some(url) => Address::of(url.as_url()),
        None => Address {
            before: String::new(),
            site: "A part of this page".into(),
            after: String::new(),
            is_secure: false,
        },
    }
}

/// How the page in a tab was encrypted. The engine can already know of the next page, so this has to
/// be about the site that the address says.
fn connection(tab: &Tab<WebView>) -> Option<Connection> {
    let page = tab.page.as_ref()?;
    let shown = page.url().filter(|url| url.scheme() == "https")?;
    let (answered, connection) = connections::of(page.id())?;
    (answered.as_url().origin() == shown.origin()).then_some(connection)
}

fn capture_in(tab: WebViewId) -> Option<Capture> {
    capture(&captures::of(tab))
}

fn capture(used: &BTreeSet<Permission>) -> Option<Capture> {
    let has = |permission| used.contains(&permission);
    match (has(Permission::Camera), has(Permission::Microphone)) {
        (true, true) => Some(Capture::Both),
        (true, false) => Some(Capture::Camera),
        (false, true) => Some(Capture::Microphone),
        (false, false) => None,
    }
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
        is_pinned: tab.is_pinned,
        group: tab.group,
        sound: match &tab.page {
            _ if tab.is_muted => Sound::Muted,
            Some(page) if sounds::is_heard(page.id()) => Sound::Heard,
            _ => Sound::None,
        },
        capture: tab.page.as_ref().and_then(|page| capture_in(page.id())),
        icon: (tab.page.as_ref()).and_then(|page| icons::icon_in(page.id())),
        is_loading: tab.is_waiting || tab.page.as_ref().is_some_and(|page| !is_done(page)),
    }
}

impl WebViewDelegate for Browser {
    fn notify_input_event_handled(
        &self,
        page: WebView,
        id: InputEventId,
        result: InputEventResult,
    ) {
        let asked = self.asked_to.borrow_mut().take_if(|(key, _)| *key == id);
        if let Some((_, order)) = asked
            && !result.contains(InputEventResult::DefaultPrevented)
            && self.page() == Some(page)
            && let Some(this) = self.this.upgrade()
        {
            this.carry_out(order);
        }
    }

    fn notify_new_frame_ready(&self, _: WebView) {
        self.draw_soon();
    }

    /// This also comes if an address had nothing to show, such as a file to download.
    fn notify_url_changed(&self, page: WebView, _: Url) {
        self.drop_old_asks(&page);
        self.set_zoom(&page);
        if let Some(tab) = self.tabs.borrow_mut().of(&page) {
            tab.is_waiting = false;
        }
        self.has_new_address.set(true);
        self.has_moved.set(true);
        self.is_changed.set(true);
    }

    fn notify_load_status_changed(&self, page: WebView, status: LoadStatus) {
        if status == LoadStatus::Started && self.page().as_ref() == Some(&page) {
            self.end_print();
            self.found.set(None);
        }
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
        self.has_moved.set(true);
        self.is_changed.set(true);
    }

    fn notify_cursor_changed(&self, page: WebView, cursor: Cursor) {
        if self.page() == Some(page) {
            self.show_cursor(cursor);
        }
    }

    /// The page closed itself.
    fn notify_closed(&self, page: WebView) {
        self.end_tab(&page);
    }

    /// The person has pressed something in the page, which now wants another tab.
    fn request_create_new(&self, opener: WebView, request: CreateNewWebViewRequest) {
        let Some(number) = self.tab_of(&opener) else {
            return;
        };
        let page = self.build(request.builder(self.page_context.clone()));
        let is_front = self.page().as_ref() == Some(&opener);
        let modifiers = self.modifiers.get();
        let command = if cfg!(target_os = "macos") {
            modifiers.super_key()
        } else {
            modifiers.control_key()
        };
        let is_for_later = self.last_button.get() == Some(MouseButton::Auxiliary) || command;
        let mut tabs = self.tabs.borrow_mut();
        let new = tabs.open_for(number, page);
        let comes_to_front = is_front && is_for_later == modifiers.shift_key();
        if comes_to_front {
            tabs.show(new);
            self.keep_calm();
        }
        drop(tabs);
        if comes_to_front {
            self.show_front();
        } else {
            self.show_pages();
        }
        self.is_changed.set(true);
    }

    fn show_embedder_control(&self, page: WebView, control: EmbedderControl) {
        let id = control.id();
        // It can arrive when the tab shows the next page already.
        let Some(mut asker) = questions::take_asker(id) else {
            return;
        };
        let bar = self.bar_height();
        let scale = self.window.scale_factor() as f32;
        let place = |place| asks::in_window(place, bar, scale);
        let number = self.next_ask();
        let ask = match control {
            EmbedderControl::SelectElement(list) => Ask::list(number, page, list, place),
            EmbedderControl::ContextMenu(menu) => {
                let Some(press) = asker.press else { return };
                let press = egui::pos2(press.x, press.y + bar as f32) / scale;
                Ask::menu(number, page, menu, press, asker.wrong.take())
            }
            EmbedderControl::ColorPicker(picker) => Ask::color(number, page, picker, place),
            EmbedderControl::SimpleDialog(dialog) => {
                let asks_again = self.answered.get() == Some(page.id());
                let address = address_of(&asker);
                Ask::dialog(number, page, id, dialog, &address, asks_again)
            }
            EmbedderControl::Tooltip(tooltip) => {
                let text = shown_text::clean(&tooltip.text, 300);
                if !text.is_empty() && self.page().as_ref() == Some(&page) {
                    let from = Instant::now() + HOVER;
                    let tooltip = Tooltip {
                        id,
                        text,
                        from,
                        is_shown: false,
                    };
                    self.tooltip.replace(Some(tooltip));
                }
                return;
            }
            EmbedderControl::FilePicker(picker) => return self.pick_files(page, picker, asker),
            EmbedderControl::InputMethod(field) => {
                // It can be one of another website, which must not get a word that was begun before.
                self.composer.borrow_mut().leave();
                self.field.replace(Some(Field {
                    id,
                    asker,
                    place: field.position(),
                }));
                return self.follow_field();
            }
        };
        self.ask(ask.by(asker));
    }

    fn hide_embedder_control(&self, page: WebView, id: EmbedderControlId) {
        let is_it = |ask: &Ask| ask.page.as_ref() == Some(&page) && ask.id == Some(id);
        if self.take_asks(is_it) && self.page().as_ref() == Some(&page) {
            self.keep_calm();
        }
        let is_it = |tooltip: &mut Tooltip| tooltip.id == id;
        if self.tooltip.borrow_mut().take_if(is_it).is_some() {
            self.draw_soon();
        }
        let is_it = |field: &mut Field| field.id == id;
        if self.field.borrow_mut().take_if(is_it).is_some() {
            self.follow_field();
        }
    }

    /// Only the server that the tab is about may ask. A picture from somewhere else in a page could
    /// make the person type the password for the page.
    fn request_authentication(&self, page: WebView, request: AuthenticationRequest) {
        let is_same = |address: &Url| address.origin() == request.url().origin();
        let mut tabs = self.tabs.borrow_mut();
        let tab = tabs.of(&page);
        let is_expected = tab.is_some_and(|tab| {
            let is_opened = tab.is_waiting && tab.opened.as_ref().is_some_and(is_same);
            is_opened || page.url().as_ref().is_some_and(is_same)
        });
        drop(tabs);
        if is_expected && !request.for_proxy() {
            // A page could ask without end, and the last one may be about the page that comes next.
            self.take_asks(|ask| ask.page.as_ref() == Some(&page) && ask.is_sign_in());
            // It's about the next page, but goes when the one that is still there does.
            let asker = questions::shown_page(page.id());
            self.ask(Ask::sign_in(self.next_ask(), page, asker, request));
        }
    }

    fn notify_fullscreen_state_changed(&self, page: WebView, is_full: bool) {
        let is_asked = !is_full || questions::is_filling(page.id()) && self.has_keyboard();
        if self.page().as_ref() != Some(&page) || self.shown_question() || !is_asked {
            if is_full {
                page.exit_fullscreen();
            }
            return;
        }
        self.set_page_full(is_full);
    }

    fn notify_status_text_changed(&self, page: WebView, _: Option<String>) {
        if self.page() == Some(page) {
            self.draw_soon();
        }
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

/// The person asks for this address themselves, so the server gets all of its cookies. A restored or
/// copied tab doesn't count, because a website may have opened it.
fn by_person(address: Url) -> UrlRequest {
    let mut request = UrlRequest::new(address);
    let mark = HeaderValue::from_static("1");
    request.headers.insert(constellation::TYPED, mark);
    request
}

/// The website with this origin, as the person knows it.
fn website(origin: &str) -> Option<String> {
    Some(Address::of(&Url::parse(origin).ok()?).site)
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
        if self.all.is_none() {
            #[cfg(target_os = "macos")]
            quitting::listen();
            let (waker, private) = (self.waker.clone(), self.private.take());
            let all = Rc::new(Common::new(waker, private, self.vault, self.updates));
            let start = self.start.take().map_or(Start::Empty, Start::Text);
            self.open(event_loop, &all, start);
            if let Some(door) = &self.door {
                let (sender, waker) = (all.visits.0.clone(), self.waker.clone());
                door.open(move |visit| {
                    let _ = sender.send(visit);
                    waker.wake();
                });
            }
            self.all = Some(all);
        }
    }

    /// Comes when the window has closed, and when macOS ends the browser from its menu, which never
    /// returns to `main`.
    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.vault.close();
        let (vault, updates) = (self.vault, self.updates);
        let finish = move || {
            vault.finish();
            printing::finish();
            if let Some(updates) = updates {
                updates.finish();
            }
        };
        lifetime::exit_within(Duration::from_secs(2), finish);
        // Before the browser starts again.
        if let Some(door) = &self.door {
            door.close();
        }
        for window in &self.windows {
            // A name that the person has just typed there counts.
            window.close_lists();
            // A file can wait for an answer, which won't come any more.
            drop(window.asks.take());
            window.remember();
        }
        if let Some(all) = &self.all {
            if let Some(last) = all.windows().last()
                && all.memory.borrow().works()
            {
                Frame::of(&last.window, last.size.get()).write();
            }
            all.downloads.borrow_mut().end();
            all.memory.borrow_mut().finish(all.starts_again.get());
        }
        if let Some(updates) = updates {
            updates.works();
        }
        for window in self.windows.drain(..) {
            // Otherwise Servo never gets to shut down.
            window.release();
        }
        self.all = None;
        // Servo has shut down now, so no more cookies come.
        finish();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(all) = self.all.clone() else { return };
        for start in all.wanted.take() {
            self.open(event_loop, &all, start);
        }
        #[cfg(target_os = "macos")]
        if quitting::is_wanted(all.is_saving())
            && let Some(window) = all.windows().last()
        {
            window.finish(Closing::Browser);
            window.come_to_front();
        }
        if self.windows.iter().any(|window| window.is_over.get()) {
            if all.starts_again.get() || self.windows.iter().all(|window| window.is_over.get()) {
                // Windows would wait for something else to happen first.
                event_loop.set_control_flow(ControlFlow::Poll);
                return event_loop.exit();
            }
            let over = self.windows.extract_if(.., |window| window.is_over.get());
            over.for_each(|window| window.leave());
        }
        let ends = self
            .windows
            .iter()
            .filter_map(|window| window.prepare_to_wait());
        let end = ends.min();
        event_loop.set_control_flow(end.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: Wake) {
        if let Some(all) = &self.all {
            self.waker.run(|| all.spin_event_loop());
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let browser = self.windows.iter().find(|window| window.window.id() == id);
        let Some(browser) = browser else { return };
        if matches!(event, WindowEvent::Focused(true)) {
            // The one that the person used last comes last.
            let is_it = |window: &Weak<Browser>| window.ptr_eq(&browser.this);
            let mut windows = browser.all.windows.borrow_mut();
            windows.retain(|window| !is_it(window));
            windows.push(browser.this.clone());
            browser.has_moved.set(true);
        }

        if let Some(is_hidden) = hides(&event)
            && browser.is_hidden.replace(is_hidden) != is_hidden
        {
            browser.show_pages();
            browser.draw_soon();
        }
        match &event {
            WindowEvent::CloseRequested => browser.finish(Closing::Window),
            WindowEvent::RedrawRequested => browser.draw(),
            WindowEvent::Resized(_) => browser.resize(),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                browser.end_print();
                let scale = Scale::new(*scale_factor as f32);
                for tab in browser.tabs.borrow().iter() {
                    if let Some(page) = &tab.page {
                        page.set_hidpi_scale_factor(scale);
                    }
                }
                browser.bar.borrow_mut().hear(&event);
                browser.over.borrow_mut().hear(&event);
                browser.start.borrow_mut().hear(&event);
                browser.note.borrow_mut().hear(&event);
                browser.capture_sign.borrow_mut().hear(&event);
                browser.close_lists();
                browser.resize();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                browser.modifiers.set(modifiers.state());
                browser.turned.set(0.0);
                browser.bar.borrow_mut().hear(&event);
                browser.over.borrow_mut().hear(&event);
                browser.start.borrow_mut().hear(&event);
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
            WindowEvent::KeyboardInput { event: key, .. } => {
                if key.state == ElementState::Pressed {
                    browser.rest_composer();
                }
                browser.hear_key(&event, key);
            }
            WindowEvent::CursorMoved { position, .. } => {
                let to = DevicePoint::new(position.x as f32, position.y as f32);
                browser.move_pointer(&event, to);
            }
            WindowEvent::MouseInput {
                device_id,
                state,
                button,
            } => {
                let down = browser.buttons_down.get();
                let action = match state {
                    ElementState::Pressed => {
                        // The bar may have come or gone under a pointer that stands still, and doesn't
                        // know yet where that is.
                        if down == 0 && browser.part_under_pointer() != browser.part.get() {
                            let to = browser.pointer.get();
                            let moved = WindowEvent::CursorMoved {
                                device_id: *device_id,
                                position: PhysicalPosition::new(to.x, to.y).cast(),
                            };
                            browser.move_pointer(&moved, to);
                        }
                        browser.buttons_down.set(down + 1);
                        MouseButtonAction::Down
                    }
                    ElementState::Released => {
                        browser.buttons_down.set(down.saturating_sub(1));
                        MouseButtonAction::Up
                    }
                };
                let button = input::mouse_button(*button);
                browser.press_mouse(&event, action, button);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                browser.turn_wheel(&event, input::wheel_delta(*delta));
            }
            // The window may never hear that a button or a key came up.
            WindowEvent::Focused(false) => {
                browser.buttons_down.set(0);
                browser.held.borrow_mut().clear();
                browser.close_lists();
                browser.over.borrow_mut().hear(&event);
                browser.hear_bar(&event);
            }
            WindowEvent::ThemeChanged(_) => {
                browser.color_frame();
                browser.change_theme();
            }
            WindowEvent::CursorLeft { .. } | WindowEvent::Focused(_) => {
                if matches!(event, WindowEvent::Focused(_)) {
                    // Not when the window loses the keyboard, because Windows only says after that
                    // which keys come up.
                    browser.keys_in_page.borrow_mut().clear();
                    // After any change of its settings, Windows takes its own color for the frame, and
                    // winit doesn't always say so.
                    if cfg!(windows) {
                        browser.color_frame();
                    }
                }
                if matches!(event, WindowEvent::CursorLeft { .. })
                    && browser.part.get() == Part::Page
                    && browser.buttons_down.get() == 0
                {
                    let left = MouseLeftViewportEvent::default();
                    browser.page_input(InputEvent::MouseLeftViewport(left));
                }
                if matches!(event, WindowEvent::CursorLeft { .. }) {
                    browser.let_bar_out(false);
                }
                browser.over.borrow_mut().hear(&event);
                browser.start.borrow_mut().hear(&event);
                browser.note.borrow_mut().hear(&event);
                browser.capture_sign.borrow_mut().hear(&event);
                browser.hear_bar(&event);
            }
            WindowEvent::Ime(ime) => browser.hear_input_method(&event, ime),
            WindowEvent::HoveredFile(_) => {
                browser.drag.borrow_mut().get_or_insert_with(Drag::new);
            }
            WindowEvent::HoveredFileCancelled => {
                let page = browser.drag.take().and_then(|drag| drag.page);
                if let Some(page) = page {
                    page.evaluate_javascript(LEAVE, |_| {});
                }
            }
            WindowEvent::DroppedFile(file) => {
                let mut drag = browser.drag.borrow_mut();
                let drag = drag.get_or_insert_with(Drag::new);
                drag.dropped.push(file.clone());
            }
            _ => {}
        }
        self.waker.wake();
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // What belongs to its pictures is deleted now, and another window may have been drawn last.
        let _ = self.window_context.make_current();
    }
}

#[cfg(test)]
mod tests {
    use winit::dpi::PhysicalSize;

    use super::*;

    #[test]
    fn zooming_goes_through_the_steps_and_ends_at_the_last() {
        assert_eq!((next_zoom(1.0, true), next_zoom(1.0, false)), (1.1, 0.9));
        // A page's zoom comes back a little different from what was set.
        assert_eq!(next_zoom(1.100_001, true), 1.25);
        let last = ZOOMS[ZOOMS.len() - 1];
        assert_eq!(
            (next_zoom(ZOOMS[0], false), next_zoom(last, true)),
            (ZOOMS[0], last)
        );
    }

    #[test]
    fn kinds_of_files_are_plain_endings() {
        assert!(is_file_kind("txt") && is_file_kind("7z"));
        for kind in [
            "",
            "*",
            "a;*.exe",
            "tar.gz",
            "a/b",
            "a b",
            "abcdefghijklmnopqrstu",
        ] {
            assert!(!is_file_kind(kind), "{kind}");
        }
    }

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
