//! Saves files that come from websites. A page never hears where its file went, or whether anybody
//! wanted it.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use constellation::downloads::{End, NewFile, Part, Parts, Stop, percent_decode};
use url::Url;

use crate::known_folders::{self, Folder};
use crate::shown_text::{self, Address};

/// In letters, with the ending. Windows has trouble with paths of more than 260 letters.
const LONGEST_NAME: usize = 120;
/// In bytes. Most systems allow 255, and the end of a name can get longer here.
const LONGEST_NAME_BYTES: usize = 220;
/// How often the window hears how far a file is.
const PAUSE: Duration = Duration::from_millis(100);
/// Added to the name of a file that isn't whole yet, so that no program opens it.
const UNFINISHED: &str = "part";
/// How much of a file that nobody has clicked on may come before the person answers, in bytes. A page
/// could fill the disk otherwise.
const MOST_UNASKED: u64 = 1_000_000_000;

/// The files of this window, the newest last. Nobody remembers them after it closes.
pub struct Downloads {
    all: Vec<Download>,
    last_number: u64,
    /// Where they go. Nothing if the system doesn't say.
    folder: Option<PathBuf>,
    /// Called from other threads when there is something new to show.
    wake: Arc<dyn Fn() + Send + Sync>,
}

pub struct Download {
    pub number: u64,
    pub name: String,
    /// Who it's from.
    pub site: String,
    /// It came encrypted.
    pub is_secure: bool,
    pub size: Option<u64>,
    /// Another program would run it.
    pub is_program: bool,
    pub state: State,
    arrived: Arc<AtomicU64>,
    result: Receiver<State>,
    stop: StopOnce,
    writer: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Arriving,
    Saved(PathBuf),
    Stopped,
    /// The person didn't want it.
    Refused,
    Failed(&'static str),
}

/// Ends a file from the list or with a no, whatever comes first.
#[derive(Clone)]
struct StopOnce(Arc<Mutex<Option<Stop>>>);

impl StopOnce {
    fn stop(&self) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// A yes of the person. If this is dropped, the file isn't kept.
pub struct Keep {
    yes: Option<Sender<()>>,
    stop: StopOnce,
}

impl Keep {
    pub fn yes(mut self) {
        if let Some(yes) = self.yes.take() {
            let _ = yes.send(());
        }
    }
}

impl Drop for Keep {
    fn drop(&mut self) {
        // The writer may wait for the server, and looks at this once it's stopped.
        if self.yes.take().is_some() {
            self.stop.stop();
        }
    }
}

impl Downloads {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            all: Vec::new(),
            last_number: 0,
            folder: known_folders::folder(Folder::Downloads),
            wake: Arc::new(wake),
        }
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Download> {
        self.all.iter()
    }

    pub fn are_arriving(&self) -> bool {
        self.all.iter().any(Download::is_arriving)
    }

    /// How much of the files that arrive now is there, from 0 to 1. Nothing if none does.
    pub fn part(&self) -> Option<f32> {
        let arriving = || self.all.iter().filter(|file| file.is_arriving());
        // Servers can say any size.
        let sizes = arriving().filter_map(|file| file.size);
        let size = sizes.fold(0, u64::saturating_add);
        let sized = arriving().filter(|file| file.size.is_some());
        let arrived: u64 = sized.map(Download::arrived).sum();
        arriving().next()?;
        Some(part_of(arrived, size))
    }

    /// Begins to save a file. With `asks_first`, it only gets its real name after a yes.
    pub fn save(&mut self, file: NewFile, asks_first: bool) -> Option<Keep> {
        let name = name_of(&file);
        let (site, is_secure) = source_of(&file);
        let stop = StopOnce(Arc::new(Mutex::new(Some(file.stop))));
        let (keep, wanted) = asks_first
            .then(|| {
                let (yes, wanted) = channel();
                let stop = stop.clone();
                let yes = Some(yes);
                (Keep { yes, stop }, wanted)
            })
            .unzip();
        let (sender, result) = channel();
        let arrived = Arc::<AtomicU64>::default();
        let job = Job {
            parts: file.parts,
            folder: self.folder.clone(),
            name: name.clone(),
            arrived: arrived.clone(),
            wanted,
            was_chosen: file.was_chosen,
            wake: self.wake.clone(),
        };
        let wake = self.wake.clone();
        let writer = thread::spawn(move || {
            let _ = sender.send(job.run());
            wake();
        });
        self.last_number += 1;
        self.all.push(Download {
            number: self.last_number,
            is_program: is_program(&name),
            name,
            site,
            is_secure,
            size: file.size,
            state: State::Arriving,
            arrived,
            result,
            stop,
            writer: Some(writer),
        });
        keep
    }

    /// Looks for files that have ended since the last time. Those that nobody wanted leave the list.
    pub fn take_ended(&mut self) -> Vec<&Download> {
        let mut ended = Vec::new();
        for file in &mut self.all {
            if let Ok(state) = file.result.try_recv() {
                if let State::Saved(path) = &state {
                    // It may have got a number.
                    file.name = shown_name(path);
                }
                file.state = state;
                file.stop.stop();
                ended.push(file.number);
            }
        }
        self.all.retain(|file| file.state != State::Refused);
        let has_ended = |file: &&Download| ended.contains(&file.number);
        self.all.iter().filter(has_ended).collect()
    }

    pub fn get(&self, number: u64) -> Option<&Download> {
        self.all.iter().find(|file| file.number == number)
    }

    /// Ends a file that arrives, and takes any other out of the list.
    pub fn stop(&mut self, number: u64) {
        self.all.retain_mut(|file| {
            if file.number != number {
                return true;
            }
            file.stop.stop();
            file.is_arriving()
        });
    }

    /// Ends all, and leaves nothing behind of those that aren't whole.
    pub fn end(&mut self) {
        for file in &self.all {
            file.stop.stop();
        }
        for file in &mut self.all {
            if let Some(writer) = file.writer.take() {
                let _ = writer.join();
            }
        }
    }
}

impl Download {
    pub fn is_arriving(&self) -> bool {
        self.state == State::Arriving
    }

    pub fn arrived(&self) -> u64 {
        self.arrived.load(Ordering::Relaxed)
    }

    /// From 0 to 1. Nothing if nobody knows how much there will be.
    pub fn part(&self) -> Option<f32> {
        self.size.map(|size| part_of(self.arrived(), size))
    }

    /// One line about it.
    pub fn about(&self) -> String {
        let arrived = size_text(self.arrived());
        let from = &self.site;
        match (&self.state, self.size) {
            (State::Arriving, Some(size)) => {
                format!("{arrived} of {} from {from}", size_text(size))
            }
            (State::Arriving | State::Saved(_), _) => format!("{arrived} from {from}"),
            (State::Stopped | State::Refused, _) => "Stopped".into(),
            (State::Failed(reason), _) => (*reason).into(),
        }
    }
}

fn part_of(arrived: u64, size: u64) -> f32 {
    if size == 0 {
        0.0
    } else {
        (arrived as f64 / size as f64).min(1.0) as f32
    }
}

/// Who a file is from, as the address bar would show it, and whether it came encrypted. The question
/// about it can be over the page of another site by then.
pub fn source_of(file: &NewFile) -> (String, bool) {
    let url = file.url.as_url();
    let is_from_page = url.scheme() == "data" || url.scheme() == "blob" && !url.origin().is_tuple();
    let named = match &file.starter {
        _ if !is_from_page => Some(url.clone()),
        Some(origin) => Url::parse(&origin.ascii_serialization()).ok(),
        None => return ("an address without a site".into(), true),
    };
    // A page in a sandbox has no name.
    let Some(url) = named else {
        return ("a page without a name".into(), true);
    };
    let origin = url.origin().ascii_serialization();
    (Address::of(&url).site, !origin.starts_with("http:"))
}

fn size_text(bytes: u64) -> String {
    let mut size = bytes as f64;
    if bytes < 1000 {
        return format!("{bytes} byte{}", if bytes == 1 { "" } else { "s" });
    }
    for unit in ["KB", "MB", "GB"] {
        size /= 1000.0;
        // 999.95 would be shown as 1000.0.
        if size < 999.95 {
            return format!("{size:.1} {unit}");
        }
    }
    format!("{:.1} TB", size / 1000.0)
}

fn shown_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    shown_text::clean(&name, 2 * LONGEST_NAME)
}

/// Whether the browser can get a file from this address. Only the page itself has the `blob:` ones.
pub fn can_fetch(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https" | "data")
}

/// What a file is called here: as the server says, or as in its address.
pub fn name_of(file: &NewFile) -> String {
    let named = file.name.as_deref().unwrap_or_default();
    let mut name = safe_name(named);
    if name.is_empty() && file.url.scheme() != "data" {
        let last = file.url.path_segments().and_then(Iterator::last);
        let last = percent_decode(last.unwrap_or_default().as_bytes());
        name = safe_name(&String::from_utf8_lossy(&last));
    }
    if name.is_empty() {
        name = "download".into();
    }
    let ending = ending(&name);
    // Addresses often end with a number, such as `2101.00001`.
    if (ending.is_empty() || ending.bytes().all(|byte| byte.is_ascii_digit()))
        && let Some(right) = file.kind.as_deref().and_then(usual_ending)
    {
        name = safe_name(&format!("{name}.{right}"));
    }
    name
}

fn usual_ending(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/json" => "json",
        "application/epub+zip" => "epub",
        "application/gzip" => "gz",
        "audio/mpeg" => "mp3",
        "image/gif" => "gif",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/svg+xml" => "svg",
        "image/webp" => "webp",
        "text/calendar" => "ics",
        "text/csv" => "csv",
        "text/html" => "html",
        "text/plain" => "txt",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        _ => return None,
    })
}

/// What comes after the last dot, in small letters. Nothing if there is no dot.
fn ending(name: &str) -> String {
    let ending = name.rsplit_once('.').map(|(_, ending)| ending);
    ending.unwrap_or_default().to_lowercase()
}

/// Turns what a server says into the name of a file in one folder, on every system. Empty if nothing
/// is left of it.
fn safe_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = name
        .chars()
        .map(|letter| match letter {
            // Windows gives these a meaning. In curly brackets, an ending can stand for a program.
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '{' | '}' => '_',
            _ => letter,
        })
        .collect();
    // This also leaves out what turns the direction, so that `exe.pdf` can't be `fdp.exe`.
    let name = shown_text::clean(&name, usize::MAX);
    // A dot at the start hides a file, and Windows leaves out dots and spaces at the end.
    let name = name.trim_matches([' ', '.']);
    let (stem, ending) = match name.rsplit_once('.') {
        Some((stem, ending)) if ending.chars().count() <= 20 => (stem, format!(".{ending}")),
        _ => (name, String::new()),
    };
    let mut short = String::new();
    for letter in stem.chars().take(LONGEST_NAME - ending.chars().count()) {
        if short.len() + letter.len_utf8() + ending.len() > LONGEST_NAME_BYTES {
            break;
        }
        short.push(letter);
    }
    let short = short.trim_end_matches([' ', '.']);
    let mark = if is_reserved(short, &ending) { "_" } else { "" };
    format!("{mark}{short}{ending}")
}

/// On Windows, these are devices, whatever comes after the first dot, or they change how the folder
/// itself looks.
fn is_reserved(stem: &str, ending: &str) -> bool {
    let first = stem.split('.').next().unwrap_or_default();
    let first = first.trim_end().to_lowercase();
    let is_numbered = |start| {
        let number = first.strip_prefix(start);
        number.is_some_and(|number| {
            let mut letters = number.chars();
            letters
                .next()
                .is_some_and(|letter| "0123456789¹²³".contains(letter))
                && letters.next().is_none()
        })
    };
    matches!(
        &*first,
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) || is_numbered("com")
        || is_numbered("lpt")
        || (stem.eq_ignore_ascii_case("desktop") && ending.eq_ignore_ascii_case(".ini"))
}

/// Endings of files that can do anything that the person can, once they are opened.
const PROGRAMS: &str = " accde action ade adp apk app appimage appinstaller applescript \
    application appref-ms appx appxbundle bash bat bin cab chm class cmd com command cpl csh deb \
    deskthemepack desktop diagcab diagpkg dll dmg docm dotm drv exe fileloc flatpak flatpakref \
    flatpakrepo gadget hlp hta img inetloc inf ins iqy iso isp jar jnlp job js jse ksh library-ms \
    lnk local mad mam mde mobileconfig mpkg msc msh msi msix msixbundle msp mst msu ocx one osax \
    out pif pkg pl potm ppam ppsm pptm prefpane prg ps1 ps1xml ps2 psc1 psd1 psm1 py pyc pyw pyz \
    rb rdp reg rpm run scf scpt scptd scr sct search-ms searchconnector-ms service \
    settingcontent-ms sh shb shs sldm slk snap so sys terminal theme themepack tool udl url vb \
    vbe vbs vhd vhdx vncloc vsto vxd webloc website wim workflow ws wsb wsc wsf wsh xbap xlam xll \
    xlsm xltm xnk xpi xrm-ms zsh ";

pub fn is_program(name: &str) -> bool {
    let ending = ending(name);
    !ending.is_empty() && !ending.contains(' ') && PROGRAMS.contains(&format!(" {ending} "))
}

/// Writes one file, on a thread of its own.
struct Job {
    parts: Parts,
    folder: Option<PathBuf>,
    name: String,
    arrived: Arc<AtomicU64>,
    /// If the person has to say yes first.
    wanted: Option<Receiver<()>>,
    was_chosen: bool,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Job {
    fn run(&self) -> State {
        let Some(folder) = &self.folder else {
            return State::Failed("There is no Downloads folder");
        };
        let result = fs::create_dir_all(folder)
            .and_then(|()| create_new(folder, &format!("{}.{UNFINISHED}", self.name)));
        let (path, file) = match result {
            Ok(new) => new,
            Err(error) => return State::Failed(reason(&error)),
        };
        let state = self.write(file, folder, &path);
        if !matches!(state, State::Saved(_)) {
            let _ = fs::remove_file(&path);
        }
        state
    }

    fn write(&self, mut file: File, folder: &Path, path: &Path) -> State {
        mark_as_from_web(path);
        let mut told = Instant::now();
        let mut wanted = self.wanted.as_ref();
        loop {
            let part = self.parts.next();
            match wanted.map(Receiver::try_recv) {
                Some(Ok(())) => wanted = None,
                Some(Err(TryRecvError::Disconnected)) => return State::Refused,
                Some(Err(TryRecvError::Empty)) | None => {}
            }
            match part {
                Part::Bytes(bytes) => {
                    if let Err(error) = file.write_all(&bytes) {
                        return State::Failed(reason(&error));
                    }
                    let size = bytes.len() as u64;
                    let arrived = self.arrived.fetch_add(size, Ordering::Relaxed) + size;
                    if wanted.is_some() && !self.was_chosen && arrived > MOST_UNASKED {
                        return State::Failed("It was too large to wait for an answer");
                    }
                    if told.elapsed() >= PAUSE {
                        told = Instant::now();
                        (self.wake)();
                    }
                }
                Part::End(End::Whole) => break,
                Part::End(_) if self.parts.is_stopped() => return State::Stopped,
                Part::End(End::Cut) => {
                    return State::Failed("The connection was lost before all of it was here");
                }
                Part::End(End::Refused) => {
                    return State::Failed(
                        "The website doesn't have this file, or Google warns about it",
                    );
                }
            }
        }
        drop(file);
        if wanted.is_some_and(|it| it.recv().is_err()) {
            return State::Refused;
        }
        if self.parts.is_stopped() {
            return State::Stopped;
        }
        // The new file keeps the name free until the other one takes its place.
        let name = match create_new(folder, &self.name) {
            Ok((name, _)) => name,
            Err(error) => return State::Failed(reason(&error)),
        };
        match fs::rename(path, &name) {
            Ok(()) => State::Saved(name),
            Err(error) => {
                let _ = fs::remove_file(&name);
                State::Failed(reason(&error))
            }
        }
    }
}

fn reason(error: &io::Error) -> &'static str {
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => "There isn't enough room on the disk",
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => {
            "The Downloads folder can't be written to"
        }
        _ => "The file couldn't be saved",
    }
}

/// Makes a file that wasn't there before, with a number in its name if there is one already.
fn create_new(folder: &Path, name: &str) -> io::Result<(PathBuf, File)> {
    let (stem, ending) = match name.rsplit_once('.') {
        Some((stem, ending)) => (stem, format!(".{ending}")),
        None => (name, String::new()),
    };
    for number in 0..1000 {
        let path = folder.join(match number {
            0 => name.to_owned(),
            _ => format!("{stem} ({number}){ending}"),
        });
        match File::create_new(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            // Windows says this if there is a folder with the name.
            Err(_) if fs::symlink_metadata(&path).is_ok() => {}
            Err(error) => return Err(error),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// Puts a file that the browser made itself into the Downloads folder, and returns what it's called.
#[cfg(target_os = "linux")]
pub fn keep(title: &str, ending: &str, bytes: &[u8]) -> Result<String, &'static str> {
    let folder = known_folders::folder(Folder::Downloads);
    let folder = folder.ok_or("There is no Downloads folder")?;
    let title = title.strip_suffix(&format!(".{ending}")).unwrap_or(title);
    let mut name = safe_name(&format!("{}.{ending}", title.replace(['/', '\\'], "_")));
    if name == ending {
        name = format!("page.{ending}");
    }
    let saved = fs::create_dir_all(&folder)
        .and_then(|()| create_new(&folder, &name))
        .and_then(|(path, mut file)| match file.write_all(bytes) {
            Ok(()) => Ok(path),
            Err(error) => {
                let _ = fs::remove_file(&path);
                Err(error)
            }
        });
    saved
        .map(|path| shown_name(&path))
        .map_err(|error| reason(&error))
}

/// Windows then warns before it opens the file, and Office doesn't run what is in it. Some disks have
/// no room for such a mark. It doesn't say which website it was.
#[cfg(windows)]
fn mark_as_from_web(path: &Path) {
    let mut stream = OsString::from(path);
    stream.push(":Zone.Identifier");
    let _ = fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// macOS then checks the file before it opens it for the first time.
#[cfg(target_os = "macos")]
fn mark_as_from_web(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    use std::time::UNIX_EPOCH;

    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_secs();
    let mark = format!("0081;{now:x};RustyBrowser;");
    let name = c"com.apple.quarantine";
    // SAFETY: both names end with a zero, and the size is the one of `mark`.
    unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            mark.as_ptr().cast(),
            mark.len(),
            0,
            0,
        );
    }
}

/// Linux has no such mark that programs look at.
#[cfg(target_os = "linux")]
fn mark_as_from_web(_: &Path) {}

/// Opens a file with the program that the system has for it.
pub fn open(path: &Path) {
    if cfg!(windows) {
        let mut quoted = OsString::from("\"");
        quoted.push(path);
        quoted.push("\"");
        run(&[quoted]);
    } else {
        run(&[path.into()]);
    }
}

/// Shows a file in the system's window for files.
pub fn show(path: &Path) {
    if cfg!(windows) {
        let mut select = OsString::from("/select,\"");
        select.push(path);
        select.push("\"");
        run(&[select]);
    } else if cfg!(target_os = "macos") {
        run(&["-R".into(), path.into()]);
    } else if let Some(folder) = path.parent() {
        // There is no common way to point at the file.
        run(&[folder.into()]);
    }
}

fn run(arguments: &[OsString]) {
    let mut command = if cfg!(windows) {
        // This passes the file on to the program that runs the desktop, which isn't a part of the
        // browser. So what opens it doesn't end with the browser.
        let windows = std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into());
        Command::new(Path::new(&windows).join("explorer.exe"))
    } else if cfg!(target_os = "macos") {
        Command::new("/usr/bin/open")
    } else {
        Command::new("xdg-open")
    };
    // Explorer wants quotes in places where Rust doesn't put them. No name can have any in it.
    #[cfg(windows)]
    for argument in arguments {
        std::os::windows::process::CommandExt::raw_arg(&mut command, argument);
    }
    #[cfg(not(windows))]
    command.args(arguments);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    // The system keeps ended programs until somebody asks how they ended.
    thread::spawn(move || match command.stderr(Stdio::null()).status() {
        Ok(_) => {}
        Err(error) => crate::app::log(&format!("Could not open a downloaded file: {error}")),
    });
}

#[cfg(test)]
mod tests {
    use constellation::downloads::{Feed, channel};

    use super::*;

    fn name(named: Option<&str>, url: &str, kind: Option<&str>) -> String {
        name_of(&new_file(named, url, kind).1)
    }

    fn new_file(named: Option<&str>, url: &str, kind: Option<&str>) -> (Feed, NewFile) {
        let (feed, parts, stop) = channel();
        let file = NewFile {
            url: servo_url::ServoUrl::parse(url).unwrap(),
            starter: None,
            name: named.map(Into::into),
            size: Some(4),
            kind: kind.map(Into::into),
            tab: None,
            was_chosen: true,
            parts,
            stop,
        };
        (feed, file)
    }

    #[test]
    fn a_file_names_the_site_that_it_is_really_from() {
        let source = |url: &str, starter: Option<&str>| {
            let mut file = new_file(None, url, None).1;
            file.starter = starter.map(|url| servo_url::ServoUrl::parse(url).unwrap().origin());
            source_of(&file)
        };
        let evil = Some("https://www.evil.example/x");
        let from = |site: &str, is_secure| (site.to_owned(), is_secure);
        assert_eq!(source("https://a.example/b", evil), from("a.example", true));
        assert_eq!(source("http://a.example/b", evil), from("a.example", false));
        // After a redirect from another site, the starter has no name any more.
        let nobody = Some("data:,");
        assert_eq!(
            source("https://a.example/b", nobody),
            from("a.example", true)
        );
        for url in ["data:,x", "blob:null/1"] {
            assert_eq!(source(url, evil), from("evil.example", true));
            let plain = Some("http://evil.example/");
            assert_eq!(source(url, plain), from("evil.example", false));
            assert_eq!(source(url, nobody), from("a page without a name", true));
        }
        let blob = "blob:http://a.example/1";
        assert_eq!(source(blob, evil), from("a.example", false));
        assert_eq!(
            source("data:,x", None),
            from("an address without a site", true)
        );
    }

    #[test]
    fn a_file_gets_the_name_that_its_server_or_address_says() {
        let url = "https://a.example/b/Some%20notes+1%26.txt?name=x.exe#y";
        assert_eq!(name(None, url, None), "Some notes+1&.txt");
        assert_eq!(name(Some("c.txt"), url, None), "c.txt");
        assert_eq!(name(Some("../"), url, None), "Some notes+1&.txt");
        assert_eq!(name(None, "https://a.example/", None), "download");
        let pdf = Some("application/pdf");
        assert_eq!(name(None, "https://a.example/", pdf), "download.pdf");
        assert_eq!(name(None, "https://a.example/2101.01", pdf), "2101.01.pdf");
        assert_eq!(name(Some("a.txt"), url, pdf), "a.txt");
        assert_eq!(
            name(None, "https://a.example/a%2F..%2Fb.txt", None),
            "b.txt"
        );
    }

    #[test]
    fn names_are_safe_on_every_system() {
        for (name, safe) in [
            ("/etc/passwd", "passwd"),
            (r"..\..\a.txt", "a.txt"),
            (r"C:\a:b.txt", "a_b.txt"),
            ("a.txt:Zone.Identifier", "a.txt_Zone.Identifier"),
            (".bashrc", "bashrc"),
            ("...", ""),
            ("a.exe. . ", "a.exe"),
            ("a\n\0b\t.txt", "a b.txt"),
            ("a\u{202e}fdp.exe", "afdp.exe"),
            ("report.pdf                    .exe", "report.pdf.exe"),
            ("CON", "_CON"),
            ("con .a.txt", "_con .a.txt"),
            ("Com1.txt", "_Com1.txt"),
            ("LPT².txt", "_LPT².txt"),
            ("com10.txt", "com10.txt"),
            ("console.txt", "console.txt"),
            ("desktop.INI", "_desktop.INI"),
            ("a.{20D04FE0}", "a._20D04FE0_"),
        ] {
            assert_eq!(safe_name(name), safe, "{name}");
        }
        for letter in ["a", "語", "🦀"] {
            let long = safe_name(&format!("{}.txt", letter.repeat(1000)));
            assert!(long.ends_with(&format!("{letter}.txt")), "{long}");
            assert!(long.len() <= LONGEST_NAME_BYTES && long.chars().count() <= LONGEST_NAME);
        }
        let long = safe_name(&"a.".repeat(1000));
        assert!(long.len() <= LONGEST_NAME, "{long}");
    }

    #[test]
    fn programs_are_known_by_their_ending() {
        for program in ["a.exe", "a.txt.EXE", "a.command", "a.library-ms", "a.sh"] {
            assert!(is_program(program), "{program}");
        }
        for other in ["exe", "a.pdf", "a.txt", "a.exe.zip", "a.", "a.exe cmd"] {
            assert!(!is_program(other), "{other}");
        }
    }

    #[test]
    fn sizes_have_the_unit_that_fits() {
        for (size, text) in [
            (0, "0 bytes"),
            (1, "1 byte"),
            (999, "999 bytes"),
            (1000, "1.0 KB"),
            (999_960, "1.0 MB"),
            (12_345_678, "12.3 MB"),
            (5_000_000_000_000, "5.0 TB"),
        ] {
            assert_eq!(size_text(size), text);
        }
    }

    fn in_folder(folder: &Path) -> Downloads {
        let mut downloads = Downloads::new(|| {});
        downloads.folder = Some(folder.join("Downloads"));
        downloads
    }

    /// The names and contents of all files that are there.
    fn files(folder: &Path) -> Vec<(String, String)> {
        let entries = fs::read_dir(folder.join("Downloads")).unwrap();
        let mut files: Vec<_> = entries
            .map(|entry| {
                let path = entry.unwrap().path();
                (shown_name(&path), fs::read_to_string(&path).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    fn end(downloads: &mut Downloads) -> State {
        let file = downloads.all.last_mut().unwrap();
        file.writer.take().unwrap().join().unwrap();
        downloads.take_ended().pop().unwrap().state.clone()
    }

    const WHOLE: Part = Part::End(End::Whole);

    #[test]
    fn a_whole_file_is_saved_and_replaces_no_other() {
        let folder = tempfile::tempdir().unwrap();
        let mut downloads = in_folder(folder.path());
        for text in ["old!", "new!"] {
            let (feed, file) = new_file(Some("a.txt"), "https://a.example", None);
            assert!(downloads.save(file, false).is_none());
            assert!(feed.send(Part::Bytes(text.into())) && feed.send(WHOLE));
            assert!(matches!(end(&mut downloads), State::Saved(_)));
        }
        let names: Vec<_> = downloads.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "a (1).txt"]);
        let about = downloads.iter().next().unwrap().about();
        assert_eq!(about, "4 bytes from a.example");
        let expected = [("a (1).txt", "new!"), ("a.txt", "old!")];
        let expected = expected.map(|(name, text)| (name.into(), text.into()));
        assert_eq!(files(folder.path()), expected);
        // Only the list forgets it.
        downloads.stop(1);
        assert_eq!(downloads.iter().count(), 1);
        assert_eq!(files(folder.path()).len(), 2);
    }

    #[test]
    fn nothing_is_left_of_a_file_that_is_not_whole() {
        let folder = tempfile::tempdir().unwrap();
        let mut downloads = in_folder(folder.path());
        let start = |downloads: &mut Downloads| {
            let (feed, file) = new_file(Some("a.txt"), "https://a.example", None);
            downloads.save(file, false);
            assert!(feed.send(Part::Bytes("half".into())));
            feed
        };
        start(&mut downloads).send(Part::End(End::Cut));
        assert!(matches!(end(&mut downloads), State::Failed(_)));
        assert!(files(folder.path()).is_empty());

        let _feed = start(&mut downloads);
        downloads.stop(2);
        assert_eq!(end(&mut downloads), State::Stopped);
        assert!(files(folder.path()).is_empty());
    }

    #[test]
    fn a_program_waits_for_a_yes() {
        let folder = tempfile::tempdir().unwrap();
        let mut downloads = in_folder(folder.path());
        let start = |downloads: &mut Downloads| {
            let (feed, file) = new_file(Some("a.exe"), "https://a.example", None);
            let keep = downloads.save(file, true).unwrap();
            assert!(feed.send(Part::Bytes("code".into())) && feed.send(WHOLE));
            keep
        };
        drop(start(&mut downloads));
        let writer = downloads.all[0].writer.take().unwrap();
        writer.join().unwrap();
        assert!(downloads.take_ended().is_empty());
        assert_eq!(downloads.iter().count(), 0);
        assert!(files(folder.path()).is_empty());

        // The rest isn't waited for, not even if the server says nothing more.
        let (feed, file) = new_file(Some("a.exe"), "https://a.example", None);
        let keep = downloads.save(file, true);
        feed.send(Part::Bytes("code".into()));
        while downloads.all[0].arrived() < 4 {
            thread::yield_now();
        }
        drop(keep);
        let writer = downloads.all[0].writer.take().unwrap();
        writer.join().unwrap();
        assert!(downloads.take_ended().is_empty());
        assert!(!feed.send(Part::Bytes("more".into())));

        let keep = start(&mut downloads);
        while downloads.all[0].arrived() < 4 {
            thread::yield_now();
        }
        assert_eq!(files(folder.path())[0].0, "a.exe.part");
        assert!(downloads.are_arriving());
        keep.yes();
        assert!(matches!(end(&mut downloads), State::Saved(_)));
        assert_eq!(files(folder.path()), [("a.exe".into(), "code".into())]);
    }

    #[test]
    fn servers_can_say_any_size() {
        let folder = tempfile::tempdir().unwrap();
        let mut downloads = in_folder(folder.path());
        let _feeds = [(); 2].map(|()| {
            let (feed, mut file) = new_file(None, "https://a.example/a", None);
            file.size = Some(u64::MAX);
            downloads.save(file, false);
            feed
        });
        assert_eq!(downloads.part(), Some(0.0));
        downloads.end();
    }

    #[test]
    fn closing_ends_all_files() {
        let folder = tempfile::tempdir().unwrap();
        let mut downloads = in_folder(folder.path());
        let (_feed, file) = new_file(None, "https://a.example/a", None);
        let _keep = downloads.save(file, true);
        downloads.end();
        assert!(files(folder.path()).is_empty());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn files_are_marked_as_from_the_web() {
        let folder = tempfile::tempdir().unwrap();
        let mut downloads = in_folder(folder.path());
        let (feed, file) = new_file(Some("a.txt"), "https://a.example", None);
        downloads.save(file, false);
        feed.send(WHOLE);
        let State::Saved(path) = end(&mut downloads) else {
            panic!("it wasn't saved");
        };
        let path = path.to_str().unwrap();
        #[cfg(windows)]
        let mark = fs::read_to_string(format!("{path}:Zone.Identifier")).unwrap();
        #[cfg(target_os = "macos")]
        let mark = {
            let mut command = Command::new("/usr/bin/xattr");
            let output = command.args(["-p", "com.apple.quarantine", path]).output();
            String::from_utf8(output.unwrap().stdout).unwrap()
        };
        assert!(
            mark.contains("ZoneId=3") || mark.contains("RustyBrowser"),
            "{mark}"
        );
    }
}
