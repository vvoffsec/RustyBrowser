//! Opens the real window of the real program, with everything that protects it, and looks at it from
//! outside as other programs can. On Linux this needs `xwininfo` from x11-utils, `Xvfb`, `sway`, and a
//! display. Without one it's skipped, or fails if `NEEDS_DISPLAY` is set.
#![cfg(not(feature = "test-prompts"))]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use rustybrowser_vault::launch::{self, Vault};
use rustybrowser_vault::protocol::{Answer, Request, decode, encode};

/// Set for the copy of this test that plays the browser, with the folder it's in.
const BROWSER: &str = "WINDOW_TEST_BROWSER";
/// Only a failure waits this long.
const PLENTY: Duration = Duration::from_secs(30);

/// The vault only talks to a program in its own folder, so this copies both and starts itself again.
#[test]
fn the_window_opens_and_closes() {
    if let Some(folder) = std::env::var_os(BROWSER) {
        return be_the_browser(Path::new(&folder));
    }
    if is_skipped() {
        return;
    }
    start_as_the_browser("the_window_opens_and_closes", None);
}

/// Where there is no display, what a window needs may be missing too.
fn is_skipped() -> bool {
    let is_skipped = cfg!(target_os = "linux") && std::env::var_os("DISPLAY").is_none();
    if is_skipped {
        assert!(std::env::var_os("NEEDS_DISPLAY").is_none(), "no display");
        println!("SKIPPED, no display");
    }
    is_skipped
}

fn start_as_the_browser(test: &str, display: Option<&str>) {
    let folder = tempfile::tempdir().unwrap();
    let browser = folder.path().join("browser.exe");
    fs::copy(std::env::current_exe().unwrap(), &browser).unwrap();
    let vault = env!("CARGO_BIN_EXE_rustybrowser-vault");
    fs::copy(vault, folder.path().join("vault.exe")).unwrap();
    let mut command = Command::new(browser);
    command.args([test, "--exact", "--nocapture"]);
    command.envs(display.map(|name| ("DISPLAY", name)));
    for name in [BROWSER, "HOME", "XDG_DATA_HOME", "LOCALAPPDATA"] {
        command.env(name, folder.path());
    }
    // So that the settings are in the folder too.
    command.env_remove("XDG_CONFIG_HOME");
    let output = command.output().unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success());
}

fn be_the_browser(folder: &Path) {
    let mut vault = launch::start(&folder.join("vault.exe")).unwrap();
    for round in 1..=2 {
        show(&vault);
        let id = vault.child.id();
        wait_for("a window", || !system::visible(id).is_empty());
        // Until it's drawn, and its process rules had a chance to end the vault.
        assert!(!vault.child.wait(Duration::from_secs(2)).unwrap());
        #[cfg(windows)]
        system::describe(id);
        for window in system::visible(id) {
            println!("round {round}: {window:?}");
            assert!(window.is_hidden_from_screenshots && window.answers);
        }
        if system::close(id) {
            wait_for("no window", || system::visible(id).is_empty());
            // What stays of it must not hold up other programs.
            assert!(system::all_answer(id));
            assert!(!vault.child.wait(Duration::from_secs(1)).unwrap());
            println!("round {round}: closed, and the vault goes on");
        }
    }
    drop(vault.connection);
    assert!(vault.child.wait(PLENTY).unwrap(), "the vault never ends");
}

fn show(vault: &Vault) {
    request(vault, &Request::ShowWindow);
}

fn request(vault: &Vault, request: &Request) {
    let connection = &vault.connection;
    connection.send(&encode(request).unwrap()).unwrap();
    let answer = connection.receive().unwrap().expect("the vault has ended");
    assert_eq!(decode::<Answer>(&answer).unwrap(), Answer::Done);
}

fn wait_for(what: &str, is_there: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_there() {
        assert!(start.elapsed() < PLENTY, "still not there: {what}");
        sleep(Duration::from_millis(100));
    }
}

/// The time to read a question begins when the display shows it, and not when it was sent there.
#[cfg(target_os = "linux")]
#[test]
fn a_question_waits_for_a_display_that_hangs() {
    person::has_a_display(
        "a_question_waits_for_a_display_that_hangs",
        person::asks_while_it_hangs,
    );
}

/// The part that combines accents and letters keeps them, and doesn't know of fields.
#[cfg(target_os = "linux")]
#[test]
fn an_accent_never_goes_to_the_next_field() {
    person::has_a_display(
        "an_accent_never_goes_to_the_next_field",
        person::leaves_an_accent,
    );
}

/// On Wayland, the compositor gets the pictures in memory that other programs may be able to open.
#[cfg(target_os = "linux")]
#[test]
fn a_secret_that_has_left_the_screen_is_nowhere_in_the_compositor() {
    if std::env::var_os(BROWSER).is_none() && Command::new("sway").arg("-v").output().is_err() {
        assert!(std::env::var_os("NEEDS_DISPLAY").is_none(), "no sway");
        println!("SKIPPED, no sway");
        return;
    }
    person::has_a_display(
        "a_secret_that_has_left_the_screen_is_nowhere_in_the_compositor",
        person::leaves_secrets_behind,
    );
}

/// What is shown has to vanish first, however long it takes to read a file.
#[cfg(target_os = "linux")]
#[test]
fn the_settings_are_read_again_only_in_front() {
    person::has_a_display(
        "the_settings_are_read_again_only_in_front",
        person::goes_to_another_window,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_window_is_as_dark_as_the_person_wants() {
    person::has_a_display(
        "the_window_is_as_dark_as_the_person_wants",
        person::chooses_dark,
    );
}

/// Otherwise nobody knows why the browser doesn't go on.
#[cfg(target_os = "linux")]
#[test]
fn a_question_behind_others_can_be_brought_back() {
    person::has_a_display(
        "a_question_behind_others_can_be_brought_back",
        person::loses_a_question,
    );
}

/// Imitates a person with a keyboard and a mouse, at a display of their own.
#[cfg(target_os = "linux")]
mod person {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::sync::mpsc::channel;

    use rustybrowser_vault::device;
    use rustybrowser_vault::protocol::{Origins, Reason};
    use rustybrowser_vault::setup::Places;
    use x11rb::NONE;
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeWindowAttributesAux,
        ConnectionExt, EventMask, ImageFormat, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
        MOTION_NOTIFY_EVENT, MapState, Window,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    use super::*;

    const TITLE: &str = "RustyBrowser vault";
    const TIME_TO_READ: Duration = Duration::from_millis(700);
    // The numbers of the keys.
    const ESCAPE: u8 = 9;
    const BACKSPACE: u8 = 22;
    const TAB: u8 = 23;
    const E: u8 = 26;
    const ENTER: u8 = 36;
    const ACCENT: u8 = 48;
    const SHIFT: u8 = 50;
    const SPACE: u8 = 65;

    pub fn has_a_display(test: &str, be_the_browser: fn(&Path)) {
        if let Some(folder) = std::env::var_os(BROWSER) {
            return be_the_browser(Path::new(&folder));
        }
        if is_skipped() {
            return;
        }
        let mut command = Command::new("Xvfb");
        command.args("-displayfd 1 -noreset -nolisten tcp".split(' '));
        let command = command.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut display = command.spawn().expect("this needs Xvfb");
        let mut number = String::new();
        let mut output = BufReader::new(display.stdout.take().unwrap());
        output.read_line(&mut number).unwrap();
        let name = format!(":{}", number.trim());
        let result = std::panic::catch_unwind(|| start_as_the_browser(test, Some(&name)));
        display.kill().unwrap();
        display.wait().unwrap();
        result.unwrap();
    }

    struct Person {
        display: RustConnection,
        root: Window,
        window: Window,
    }

    impl Person {
        fn new() -> Person {
            let (display, screen) = x11rb::connect(None).unwrap();
            let root = display.setup().roots[screen].root;
            Person {
                display,
                root,
                window: NONE,
            }
        }

        fn find(&mut self, name: &str) {
            let is_it = |window: &Window| {
                // The vault makes its window before it shows it, and only a shown one can get the
                // keyboard.
                let state = self.display.get_window_attributes(*window).unwrap();
                if !(state.reply()).is_ok_and(|it| it.map_state == MapState::VIEWABLE) {
                    return false;
                }
                let found = (self.display)
                    .get_property(false, *window, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 100)
                    .unwrap();
                found.reply().is_ok_and(|it| it.value == name.as_bytes())
            };
            let find = || {
                let all = self.display.query_tree(self.root).unwrap().reply().unwrap();
                all.children.into_iter().find(is_it)
            };
            wait_for("a window", || find().is_some());
            self.window = find().unwrap();
        }

        fn focus(&self, window: Window) {
            let set =
                (self.display).set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
            set.unwrap().check().unwrap();
        }

        fn picture(&self) -> Vec<u8> {
            let area = self.display.get_geometry(self.window).unwrap();
            let area = area.reply().unwrap();
            let (format, width, height) = (ImageFormat::Z_PIXMAP, area.width, area.height);
            let picture = (self.display).get_image(format, self.window, 0, 0, width, height, !0);
            picture.unwrap().reply().unwrap().data
        }

        /// Some pixels of one row.
        fn part(&self, x: usize, y: usize, count: usize) -> Vec<u8> {
            let area = self.display.get_geometry(self.window).unwrap();
            let start = (y * usize::from(area.reply().unwrap().width) + x) * 4;
            self.picture()[start..start + count * 4].to_vec()
        }

        /// Once nothing moves any more.
        fn still_picture(&self) -> Vec<u8> {
            wait_for("the end of all motion", || {
                let before = self.picture();
                sleep(Duration::from_millis(300));
                before == self.picture()
            });
            self.picture()
        }

        /// What comes too early does nothing, and nobody knows how long a slow computer takes.
        fn hit_until(&self, keys: &[u8], is_done: impl Fn() -> bool) {
            wait_for("what the keys do", || {
                sleep(TIME_TO_READ);
                self.hit(keys);
                (0..50).any(|_| {
                    sleep(Duration::from_millis(100));
                    is_done()
                })
            });
        }

        /// To the page that suggests a master password, and has two fields for it.
        fn begin_new_vault(&self) {
            let is_first_page = || self.part(240, 60, 1)[0] < 50;
            wait_for("the first page", is_first_page);
            // "Create my vault".
            self.hit_until(&[TAB, ENTER], || !is_first_page());
        }

        fn send(&self, kind: u8, which: u8, x: i16, y: i16) {
            let sent = (self.display).xtest_fake_input(kind, which, 0, self.root, x, y, 0);
            sent.unwrap().check().unwrap();
        }

        fn hit(&self, keys: &[u8]) {
            for key in keys {
                self.send(KEY_PRESS_EVENT, *key, 0, 0);
                self.send(KEY_RELEASE_EVENT, *key, 0, 0);
            }
        }

        fn click(&self, x: i16, y: i16) {
            let place = self
                .display
                .translate_coordinates(self.window, self.root, x, y);
            let place = place.unwrap().reply().unwrap();
            self.send(MOTION_NOTIFY_EVENT, 0, place.dst_x, place.dst_y);
            self.send(BUTTON_PRESS_EVENT, 1, 0, 0);
            self.send(BUTTON_RELEASE_EVENT, 1, 0, 0);
        }
    }

    /// Asks for the master password, whatever is in the file.
    fn start_with_question(folder: &Path) -> Vault {
        let places = Places::standard().unwrap();
        device::create(&places.folder).unwrap();
        fs::write(places.vault(), "made up").unwrap();
        let vault = launch::start(&folder.join("vault.exe")).unwrap();
        let page = Origins {
            from_the_tab: vec!["https://example.com".into()],
        };
        let request = encode(&Request::FindLogins { page, ask: true }).unwrap();
        vault.connection.send(&request).unwrap();
        vault
    }

    pub fn loses_a_question(folder: &Path) {
        let mut person = Person::new();
        // As a window manager, which is who gets asked for this.
        let listens = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        let display = &person.display;
        let set = display.change_window_attributes(person.root, &listens);
        set.unwrap().check().unwrap();
        let name = display.intern_atom(false, b"_NET_ACTIVE_WINDOW").unwrap();
        let to_front = name.reply().unwrap().atom;

        let mut vault = start_with_question(folder);
        person.find(TITLE);
        let was_asked = || {
            let events = std::iter::from_fn(|| person.display.poll_for_event().unwrap());
            let is_it = |event: &Event| {
                matches!(event, Event::ClientMessage(it)
                    if (it.type_, it.window) == (to_front, person.window))
            };
            // Takes all of them, so that none is left for the next time.
            events.filter(is_it).count() > 0
        };
        let raise = || (vault.connection).send(&encode(&Request::Raise).unwrap());
        wait_for("the question", was_asked);
        person.focus(person.window);
        person.still_picture();
        was_asked();
        person.focus(NONE);
        wait_for("the question again", || {
            raise().unwrap();
            was_asked()
        });
        drop(vault.connection);
        assert!(vault.child.wait(PLENTY).unwrap());
    }

    pub fn asks_while_it_hangs(folder: &Path) {
        let mut vault = start_with_question(folder);
        let mut person = Person::new();
        person.find(TITLE);
        // The question looks different in front. The display has to hang after the vault has begun to
        // draw that, and before it's there. While one program holds it, it does nothing for others.
        let shown = [5, 3, 1, 0, 0, 0].into_iter().find_map(|wait| {
            person.focus(NONE);
            sleep(Duration::from_millis(500));
            let before = person.picture();
            person.focus(person.window);
            sleep(Duration::from_millis(wait));
            person.display.grab_server().unwrap().check().unwrap();
            let is_in_time = person.picture() == before;
            if is_in_time {
                sleep(Duration::from_secs(1));
            }
            let now = Instant::now();
            person.display.ungrab_server().unwrap().check().unwrap();
            is_in_time.then_some(now)
        });
        sleep(Duration::from_millis(100));
        let (sender, answers) = channel();
        let connection = vault.connection;
        std::thread::spawn(move || sender.send(connection.receive().unwrap().unwrap()));
        person.hit(&[ESCAPE]);
        // Or this computer is too quick or too slow to say anything about the time.
        if shown.is_some_and(|shown| shown.elapsed() < Duration::from_millis(400)) {
            let early = answers.recv_timeout(Duration::from_millis(300));
            assert!(early.is_err(), "answered before anybody could read it");
        }
        let answer = (0..30).find_map(|_| {
            let answer = answers.recv_timeout(TIME_TO_READ).ok();
            person.hit(&[ESCAPE]);
            answer
        });
        let answer = decode::<Answer>(&answer.expect("no answer"));
        assert_eq!(answer.unwrap(), Answer::Refused(Reason::Declined));
        assert!(vault.child.wait(PLENTY).unwrap());
    }

    pub fn leaves_an_accent(folder: &Path) {
        let mut person = Person::new();
        let acute = 0xfe51;
        let set = person
            .display
            .change_keyboard_mapping(1, ACCENT, 1, &[acute]);
        set.unwrap().check().unwrap();
        let mut vault = launch::start(&folder.join("vault.exe")).unwrap();
        show(&vault);
        person.find(TITLE);
        person.focus(person.window);
        person.begin_new_vault();
        let show_link = person.part(738, 433, 32);
        person.hit(&[ACCENT]);
        person.click(490, 475);
        person.hit(&[E, TAB]);
        // The first field says that something is missing, so the link of the second one moves down.
        let link = || person.part(738, 459, 32);
        wait_for("the message", || link() == show_link);
        person.hit_until(&[SPACE], || link() != show_link);
        let after_accent = person.still_picture();
        let replace_with = |keys| {
            person.send(KEY_PRESS_EVENT, SHIFT, 0, 0);
            person.hit(&[TAB]);
            person.send(KEY_RELEASE_EVENT, SHIFT, 0, 0);
            person.hit(&[BACKSPACE]);
            person.hit(keys);
            person.hit(&[TAB]);
            person.still_picture()
        };
        wait_for("a letter with an accent", || {
            replace_with(&[ACCENT, E]) != after_accent
        });
        wait_for("the same letter as before, which had no accent", || {
            replace_with(&[E]) == after_accent
        });
        drop(vault.connection);
        assert!(vault.child.wait(PLENTY).unwrap());
    }

    pub fn goes_to_another_window(folder: &Path) {
        use std::io::{ErrorKind, Read};
        use std::os::fd::FromRawFd;

        let settings = folder.join(".config");
        fs::create_dir(&settings).unwrap();
        fs::write(settings.join("kdeglobals"), "").unwrap();
        let mut vault = launch::start(&folder.join("vault.exe")).unwrap();
        show(&vault);
        let mut person = Person::new();
        person.find(TITLE);
        person.focus(person.window);
        person.begin_new_vault();
        let in_front = person.still_picture();

        let name = std::ffi::CString::new(settings.to_str().unwrap()).unwrap();
        // SAFETY: the name ends with a zero, and nothing else has what the first call returns.
        let opened = unsafe {
            let watch = libc::inotify_init1(libc::IN_NONBLOCK);
            assert!(libc::inotify_add_watch(watch, name.as_ptr(), libc::IN_OPEN) >= 0);
            fs::File::from_raw_fd(watch)
        };
        let were_read = || match (&opened).read(&mut [0; 4096]) {
            Ok(_) => true,
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::WouldBlock);
                false
            }
        };
        person.focus(NONE);
        wait_for("the window behind", || person.picture() != in_front);
        assert!(!were_read());
        person.focus(person.window);
        wait_for("the settings", were_read);
        drop(vault.connection);
        assert!(vault.child.wait(PLENTY).unwrap());
    }

    pub fn chooses_dark(folder: &Path) {
        let mut vault = launch::start(&folder.join("vault.exe")).unwrap();
        let choose = |is_dark| request(&vault, &Request::SetTheme { is_dark });
        choose(Some(true));
        show(&vault);
        let mut person = Person::new();
        person.find(TITLE);
        // The corner is only background.
        let is_dark = || person.part(2, 2, 1)[0] < 0x80;
        // Before the first picture, it could be anything.
        person.still_picture();
        assert!(is_dark());
        choose(None);
        wait_for("a light window", || !is_dark());
        choose(Some(true));
        wait_for("a dark window", is_dark);
        drop(vault.connection);
        assert!(vault.child.wait(PLENTY).unwrap());
    }

    /// sway in a window of the X server, with only the vault on its display.
    struct Sway {
        child: std::process::Child,
        folder: std::path::PathBuf,
    }

    impl Sway {
        fn start(folder: &Path) -> Sway {
            let folder = folder.join("sway");
            fs::create_dir(&folder).unwrap();
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
            let config = folder.join("config");
            fs::write(&config, "default_border none\nxwayland disable\n").unwrap();
            let mut command = Command::new("sway");
            command.arg("-c").arg(config);
            command.env("XDG_RUNTIME_DIR", &folder);
            command.env("SWAYSOCK", folder.join("orders"));
            command.envs([("WLR_BACKENDS", "x11"), ("WLR_RENDERER", "pixman")]);
            command.stdout(Stdio::null()).stderr(Stdio::null());
            let child = command.spawn().unwrap();
            let sway = Sway { child, folder };
            wait_for("sway", || sway.orders(&["-t", "get_version"]));
            sway
        }

        fn orders(&self, orders: &[&str]) -> bool {
            let mut command = Command::new("swaymsg");
            command.arg("-s").arg(self.folder.join("orders"));
            command.args(orders).output().unwrap().status.success()
        }

        /// Whether one of the vault's pictures that sway has contains these pixels.
        fn has(&self, pixels: &[u8]) -> bool {
            let all = fs::read_dir(format!("/proc/{}/fd", self.child.id())).unwrap();
            all.flatten().any(|file| {
                let is_picture = fs::read_link(file.path())
                    .is_ok_and(|name| name.to_string_lossy().contains("memfd:softbuffer"));
                let picture = is_picture.then(|| fs::read(file.path()).unwrap_or_default());
                let picture = picture.unwrap_or_default();
                (picture.windows(pixels.len()).step_by(4)).any(|part| part == pixels)
            })
        }
    }

    impl Drop for Sway {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    pub fn leaves_secrets_behind(folder: &Path) {
        let sway = Sway::start(folder);
        // SAFETY: nothing else runs in this program yet.
        unsafe {
            std::env::set_var("XDG_RUNTIME_DIR", &sway.folder);
            std::env::set_var("WAYLAND_DISPLAY", "wayland-1");
        }
        let mut person = Person::new();
        person.find("");
        person.focus(person.window);
        let mut vault = launch::start(&folder.join("vault.exe")).unwrap();
        show(&vault);
        person.begin_new_vault();
        let link = || person.part(764, 341, 24);
        let show_link = link();
        person.hit(&[E, E, TAB]);
        person.hit_until(&[SPACE], || link() != show_link);
        person.still_picture();
        let (suggested, typed) = (person.part(253, 238, 300), person.part(244, 384, 24));
        assert!(sway.has(&suggested) && sway.has(&typed));

        // Nobody sees the window there, so sway asks for no picture.
        assert!(sway.orders(&["workspace 2"]));
        wait_for("a picture without the password", || !sway.has(&typed));
        assert!(sway.has(&suggested));
        assert!(sway.orders(&["[app_id=rustybrowser-vault] kill"]));
        wait_for("no picture with a secret", || !sway.has(&suggested));
        assert!(!vault.child.wait(Duration::from_millis(100)).unwrap());
        drop(vault.connection);
        assert!(vault.child.wait(PLENTY).unwrap());
    }
}

#[derive(Debug)]
struct Window {
    is_hidden_from_screenshots: bool,
    /// Whether it reacts to messages.
    answers: bool,
}

#[cfg(windows)]
mod system {
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowDisplayAffinity, GetWindowRect,
        GetWindowThreadProcessId, IsWindowVisible, PostMessageW, SMTO_ABORTIFHUNG,
        SendMessageTimeoutW, WDA_NONE, WM_CLOSE, WM_NULL,
    };
    use windows_sys::core::BOOL;

    use super::Window;

    fn all(id: u32) -> Vec<HWND> {
        unsafe extern "system" fn add(window: HWND, found: LPARAM) -> BOOL {
            // SAFETY: this is the list below, which nothing else uses meanwhile.
            unsafe { &mut *(found as *mut Vec<HWND>) }.push(window);
            1
        }
        let mut found: Vec<HWND> = Vec::new();
        // SAFETY: `add` only uses the list during this call.
        unsafe { EnumWindows(Some(add), (&raw mut found) as LPARAM) };
        found.retain(|window| {
            let mut owner = 0;
            // SAFETY: a window that is gone by now only gives an error.
            unsafe { GetWindowThreadProcessId(*window, &mut owner) };
            owner == id
        });
        found
    }

    /// winit's window for messages between threads. Windows counts it as visible, but it's layered
    /// and never gets a picture, so nobody sees it.
    const HELPER: &str = "Winit Thread Event Target";

    fn class(window: HWND) -> String {
        let mut name = [0; 100];
        // SAFETY: as above, and the size is the right one.
        let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
        String::from_utf16_lossy(&name[..length as usize])
    }

    fn shown(id: u32) -> impl Iterator<Item = HWND> {
        // SAFETY: as above.
        let is_visible = |window: &HWND| unsafe { IsWindowVisible(*window) } != 0;
        let all = all(id).into_iter().filter(is_visible);
        all.filter(|window| class(*window) != HELPER)
    }

    /// So that a failure can be explained.
    pub fn describe(id: u32) {
        for window in all(id) {
            let mut area = RECT::default();
            // SAFETY: as above.
            let is_visible = unsafe {
                GetWindowRect(window, &mut area);
                IsWindowVisible(window) != 0
            };
            let (width, height) = (area.right - area.left, area.bottom - area.top);
            let class = class(window);
            println!("    {class:?}, {width} x {height}, visible: {is_visible}");
        }
    }

    fn answers(window: HWND) -> bool {
        // SAFETY: as above, and this message means nothing.
        unsafe {
            SendMessageTimeoutW(window, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 3000, null_mut()) != 0
        }
    }

    pub fn visible(id: u32) -> Vec<Window> {
        let look = |window| {
            let mut affinity = WDA_NONE;
            // SAFETY: as above.
            unsafe { GetWindowDisplayAffinity(window, &mut affinity) };
            Window {
                is_hidden_from_screenshots: affinity != WDA_NONE,
                answers: answers(window),
            }
        };
        shown(id).map(look).collect()
    }

    pub fn close(id: u32) -> bool {
        for window in shown(id) {
            // SAFETY: as above.
            unsafe { PostMessageW(window, WM_CLOSE, 0, 0) };
        }
        true
    }

    pub fn all_answer(id: u32) -> bool {
        all(id).into_iter().all(answers)
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::ffi::c_void;

    use super::Window;

    type Object = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        static kCGWindowOwnerPID: Object;
        static kCGWindowSharingState: Object;
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> Object;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(array: Object) -> isize;
        fn CFArrayGetValueAtIndex(array: Object, index: isize) -> Object;
        fn CFDictionaryGetValue(dictionary: Object, key: Object) -> Object;
        fn CFNumberGetValue(number: Object, kind: isize, value: *mut i32) -> u8;
        fn CFRelease(object: Object);
    }

    fn number(window: Object, key: Object) -> Option<i32> {
        const INT_32: isize = 3;
        let mut value = 0;
        // SAFETY: the callers pass a dictionary of the list and one of its keys for numbers.
        unsafe {
            let number = CFDictionaryGetValue(window, key);
            (!number.is_null() && CFNumberGetValue(number, INT_32, &mut value) != 0)
                .then_some(value)
        }
    }

    pub fn visible(id: u32) -> Vec<Window> {
        const ON_SCREEN_ONLY: u32 = 1;
        let mut found = Vec::new();
        // SAFETY: the list is ours until it's released, and its dictionaries live as long.
        unsafe {
            let list = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0);
            assert!(!list.is_null(), "no access to the screen");
            for index in 0..CFArrayGetCount(list) {
                let window = CFArrayGetValueAtIndex(list, index);
                if number(window, kCGWindowOwnerPID) == Some(id as i32) {
                    found.push(Window {
                        is_hidden_from_screenshots: number(window, kCGWindowSharingState)
                            == Some(0),
                        // Nobody can ask that from outside without the person's permission.
                        answers: true,
                    });
                }
            }
            CFRelease(list);
        }
        found
    }

    /// Needs the person's permission too.
    pub fn close(_: u32) -> bool {
        false
    }

    pub fn all_answer(_: u32) -> bool {
        true
    }
}

#[cfg(target_os = "linux")]
mod system {
    use std::process::Command;

    use super::Window;

    pub fn visible(_: u32) -> Vec<Window> {
        let mut look = Command::new("xwininfo");
        look.args(["-name", "RustyBrowser vault", "-stats"]);
        let output = look.output().expect("this needs xwininfo from x11-utils");
        let is_there = String::from_utf8_lossy(&output.stdout).contains("Map State: IsViewable");
        // X11 has no way to hide a window from screenshots, and this doesn't say whether it answers.
        let window = is_there.then_some(Window {
            is_hidden_from_screenshots: true,
            answers: true,
        });
        window.into_iter().collect()
    }

    pub fn close(_: u32) -> bool {
        false
    }

    pub fn all_answer(_: u32) -> bool {
        true
    }
}
