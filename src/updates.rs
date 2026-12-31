//! Keeps the browser up to date by itself. See `docs/updates.md`.

use std::env::consts::{ARCH, OS};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use aws_lc_rs::digest::{Context, SHA256};
use flate2::read::GzDecoder;
use http_body_util::{BodyExt, Empty};
use net::connector::{
    CACertificates, CertificateErrorOverrideManager, create_http_client, create_tls_config,
};
use servo::EventLoopWaker;
use tar::{Archive, Unpacked};
use tokio::runtime::Builder;
use url::Url;

use crate::app::log;
use crate::lifetime;
use crate::versions::{self, COMPLETE, IN_USE, RUNS, START, TIME_TO_CRASH, TRIES, Version, WORKED};
use signed::Update;

mod signed;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The public key for all releases, from `sign-updates`. While it's empty, nothing is updated.
const KEY: &[u8] = include_bytes!("updates/public-key");

const RELEASES: &str = "https://github.com/vvoffsec/RustyBrowser/releases";

const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

/// How long to leave a version alone that didn't work.
const TIME_TO_TRY_AGAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// Without a limit, a server that stops halfway could keep updates away for good. The limit for the
/// text is short, because a start doesn't count as good before it has come.
const TIME_FOR_TEXT: Duration = Duration::from_secs(30);
const TIME_FOR_ARCHIVE: Duration = Duration::from_secs(60 * 60);

/// Much more than the signatures and the names of all files take, in bytes.
const LONGEST_TEXT: u64 = 100_000;

pub struct Updates {
    /// This browser. When it's started again, it chooses the newest version.
    program: PathBuf,
    /// Where the newer versions are.
    folder: PathBuf,
    source: Source,
    /// The files of this version, if it was downloaded by an earlier one.
    own: Option<PathBuf>,
    is_ready: AtomicBool,
    has_news: AtomicBool,
    starts_again: Mutex<bool>,
}

struct Source {
    releases: String,
    key: Vec<u8>,
}

impl Source {
    #[cfg(not(feature = "test-updates"))]
    fn new() -> Option<Self> {
        (!KEY.is_empty()).then(|| Self {
            releases: RELEASES.into(),
            key: KEY.into(),
        })
    }

    /// The tests have their own server and key.
    #[cfg(feature = "test-updates")]
    fn new() -> Option<Self> {
        let _ = (KEY, RELEASES);
        Some(Self {
            releases: std::env::var("TEST_RELEASES").ok()?,
            key: fs::read(std::env::var_os("TEST_KEY")?).ok()?,
        })
    }
}

#[cfg(all(feature = "test-updates", not(debug_assertions)))]
compile_error!("test-updates takes updates from anyone, so it must never be in a real build");

impl Updates {
    /// Nothing if the browser wasn't installed, such as after `cargo run`. Call this before there is
    /// any other thread. If there is a newer version, that one starts instead, because people can pin
    /// the browser itself to a bar of their system instead of the start program.
    pub fn new() -> Option<&'static Self> {
        let program = std::env::current_exe().ok()?;
        let folder = program.with_file_name("");
        let is_downloaded = folder.join(COMPLETE).exists();
        if !is_downloaded && !folder.ends_with("files") {
            return None;
        }
        if std::env::var_os(START).is_none() {
            versions::start_newest();
        }
        // SAFETY: the caller makes sure that no other thread uses the environment.
        unsafe { std::env::remove_var(START) };
        let own = is_downloaded.then_some(folder);
        if let Some(own) = &own {
            keep_locked(&own.join(IN_USE));
            // An older window has removed this version in the meantime.
            if !own.join(COMPLETE).exists() {
                versions::start_newest();
            }
        }
        Some(Box::leak(Box::new(Self {
            program,
            folder: versions::folder()?,
            source: Source::new()?,
            own,
            is_ready: AtomicBool::new(false),
            has_news: AtomicBool::new(false),
            starts_again: Mutex::new(false),
        })))
    }

    /// Looks for updates from now on. Call this once Servo runs, because it does the downloads.
    pub fn begin(&'static self, waker: Box<dyn EventLoopWaker>) {
        thread::spawn(move || {
            thread::sleep(TIME_TO_CRASH);
            if let Some(own) = &self.own {
                keep_locked(&own.join(RUNS));
            }
            self.look(&*waker);
            // Not earlier: a version that crashes before it has loaded its fix would never get it. It
            // doesn't matter whether there was an answer, because people can be offline.
            self.works();
            self.remove_older();
            loop {
                thread::sleep(CHECK_EVERY);
                self.look(&*waker);
            }
        });
    }

    fn look(&self, waker: &dyn EventLoopWaker) {
        if let Err(error) = self.check() {
            log(&format!("Couldn't look for updates: {error}"));
        }
        // Another window may have installed it.
        let is_ready = (versions::all(&self.folder).into_iter())
            .filter(|version| *version > Version::own())
            .any(|version| versions::is_usable(&self.place(version)));
        if self.is_ready.swap(is_ready, Ordering::Relaxed) != is_ready {
            self.has_news.store(true, Ordering::Relaxed);
            waker.wake();
        }
    }

    /// Whether the next start brings a newer version.
    pub fn is_ready(&self) -> bool {
        self.is_ready.load(Ordering::Relaxed)
    }

    /// Whether [`Self::is_ready`] has changed since the last call.
    pub fn has_news(&self) -> bool {
        self.has_news.swap(false, Ordering::Relaxed)
    }

    /// The starts until now didn't fail. A version that doesn't get here is given up after a few. Also
    /// call this when the browser closes normally.
    pub fn works(&self) {
        if let Some(own) = &self.own {
            let _ = File::create(own.join(WORKED));
        }
        self.was_no_try();
    }

    /// This start says nothing about the version, because another browser runs already.
    pub fn was_no_try(&self) {
        if let Some(own) = &self.own {
            for name in TRIES {
                let _ = fs::remove_file(own.join(name));
            }
        }
    }

    /// Has [`Self::finish`] start the browser again.
    pub fn start_again(&self) {
        *self.starts_again() = true;
    }

    fn starts_again(&self) -> MutexGuard<'_, bool> {
        (self.starts_again.lock()).unwrap_or_else(PoisonError::into_inner)
    }

    /// Call this last, when the browser closes. If two threads do, neither returns before the other
    /// browser has started, because the process ends right after that.
    pub fn finish(&self) {
        let mut starts_again = self.starts_again();
        if std::mem::take(&mut *starts_again)
            && let Err(error) = lifetime::start_outliving_browser(&mut Command::new(&self.program))
        {
            log(&format!("The browser couldn't start again: {error}"));
        }
    }

    fn place(&self, version: Version) -> PathBuf {
        self.folder.join(version.to_string())
    }

    /// Keeps the last one that has worked, in case this one fails later. The one that came with the
    /// download may be years old, with holes that everybody knows.
    fn remove_older(&self) {
        let older: Vec<_> = (versions::all(&self.folder).into_iter())
            .filter(|version| *version < Version::own())
            .map(|version| self.place(version))
            .collect();
        let kept =
            (older.iter()).find(|place| place.join(WORKED).exists() && versions::is_usable(place));
        for place in &older {
            if Some(place) != kept {
                let _ = remove(place);
            }
        }
    }

    /// Installs the newest release, unless it's here already.
    fn check(&self) -> Result<()> {
        fs::create_dir_all(&self.folder)?;
        // Another window may do it right now.
        let alone = File::create(self.folder.join(IN_USE))?;
        alone.lock()?;
        let releases = &self.source.releases;
        let mut text = Vec::new();
        download(
            &format!("{releases}/latest/download/update"),
            LONGEST_TEXT,
            TIME_FOR_TEXT,
            &mut text,
        )?;
        let system = format!("{ARCH}-{OS}");
        let update = Update::read(&text, &self.source.key, &system)
            .ok_or("the newest release isn't signed by us, or isn't for this system")?;
        let place = self.place(update.version);
        if update.version <= Version::own() || is_there(&place) {
            return Ok(());
        }

        let archive = self.folder.join("download");
        let result = self.install(&update, &system, &archive, &place);
        // What is left could fill the disk.
        let _ = fs::remove_file(archive);
        result
    }

    fn install(&self, update: &Update, system: &str, archive: &Path, place: &Path) -> Result<()> {
        let (releases, version) = (&self.source.releases, update.version);
        let mut file = Hashed(File::create(archive)?, Context::new(&SHA256));
        let url = format!("{releases}/download/v{version}/rustybrowser-{version}-{system}.tar.gz");
        download(&url, update.size, TIME_FOR_ARCHIVE, &mut file)?;
        let hash = file.1.finish();
        let hash: String = (hash.as_ref().iter())
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if hash != update.sha256 {
            return Err("the update isn't the file that was signed".into());
        }
        // Somebody may have opened the version during the download, and now it works.
        if is_there(place) {
            return Ok(());
        }
        if place.exists() {
            remove(place)?;
        }
        fs::create_dir(place)?;
        let result = unpack(archive, place).and_then(|()| File::create(place.join(COMPLETE)));
        if result.is_err() {
            let _ = fs::remove_dir_all(place);
        }
        result?;
        Ok(())
    }
}

/// Removes a version, unless a window uses it.
fn remove(place: &Path) -> io::Result<()> {
    // Whoever starts it from now on waits for this lock, and then sees that it's gone.
    let in_use = File::create(place.join(IN_USE))?;
    in_use.try_lock()?;
    // Without this file, nobody starts what is left if the rest fails.
    let _ = fs::remove_file(place.join(COMPLETE));
    fs::remove_dir_all(place)
}

/// Until the browser ends.
fn keep_locked(path: &Path) {
    let mut options = File::options();
    // Windows only locks files that can be read or written.
    options.read(true).write(true).create(true).truncate(false);
    if let Ok(file) = options.open(path)
        && file.lock_shared().is_ok()
    {
        std::mem::forget(file);
    }
}

/// Whether to leave a version as it is. That's also so while a window uses it. But one that was given up
/// is worth another try: its files may be damaged, or the computer was turned off while it started. If
/// it has never worked, it has to wait, because it would probably fail again.
fn is_there(place: &Path) -> bool {
    let given_up = place.join(TRIES[TRIES.len() - 1]).metadata();
    // The clock was wrong then if that is still to come.
    let is_long_ago = (given_up.and_then(|file| file.modified()))
        .is_ok_and(|time| time.elapsed().map_or(true, |time| time > TIME_TO_TRY_AGAIN));
    versions::is_locked(&place.join(IN_USE))
        || place.join(COMPLETE).exists()
            && (versions::is_usable(place) || !(is_long_ago || place.join(WORKED).exists()))
}

/// Takes the program's own files out of a release. The rest is for people who install it by hand.
/// Fails rather than leave out a file, because the version would then count as complete.
fn unpack(archive: &Path, place: &Path) -> io::Result<()> {
    let file = BufReader::new(File::open(archive)?);
    for entry in Archive::new(GzDecoder::new(file)).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if !path.parent().is_some_and(|it| it.ends_with("files")) {
            continue;
        }
        match path.file_name() {
            Some(name) if entry.header().entry_type().is_file() => {
                if let Unpacked::File(file) = entry.unpack(place.join(name))? {
                    // Otherwise a power cut could leave a complete version with half a program.
                    file.sync_all()?;
                }
            }
            _ => return Err(io::Error::other(format!("{path:?} isn't a plain file"))),
        }
    }
    versions::program(place).metadata()?;
    Ok(())
}

struct Hashed(File, Context);

impl Write for Hashed {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let size = self.0.write(data)?;
        self.1.update(&data[..size]);
        Ok(size)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Servo does this as for pages, with post-quantum keys if the server knows them. But nothing depends
/// on that: what comes from here has to be signed. It has a runtime of its own, because a page can keep
/// all threads busy that look up names for Servo.
fn download(address: &str, limit: u64, time: Duration, to: &mut impl Write) -> Result<()> {
    let certificates = CertificateErrorOverrideManager::new();
    let client = create_http_client(create_tls_config(
        CACertificates::Default,
        false,
        certificates,
    ));
    let load = async {
        let mut url = Url::parse(address)?;
        // GitHub sends us on to another server, once or twice.
        for _ in 0..5 {
            if url.scheme() != "https" && !cfg!(any(test, feature = "test-updates")) {
                break;
            }
            let request = http::Request::get(url.as_str())
                .header(http::header::USER_AGENT, "RustyBrowser")
                .body(Empty::new().map_err(|never| match never {}).boxed())?;
            let mut answer = client.request(request).await?;
            if answer.status().is_redirection() {
                let next = answer.headers().get(http::header::LOCATION);
                url = url.join(next.ok_or("a redirect leads nowhere")?.to_str()?)?;
                continue;
            }
            if answer.status() != http::StatusCode::OK {
                return Err(format!("{url} answered {}", answer.status()).into());
            }
            let mut left = limit;
            while let Some(frame) = answer.body_mut().frame().await {
                let Ok(data) = frame?.into_data() else {
                    continue;
                };
                left = (left.checked_sub(data.len() as u64)).ok_or("the file is too large")?;
                to.write_all(&data)?;
            }
            return Ok(());
        }
        Err("the redirects lead nowhere".into())
    };
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(async { tokio::time::timeout(time, load).await });
    // Doesn't wait for a lookup that still runs.
    runtime.shutdown_background();
    result?
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::time::SystemTime;

    use flate2::{Compression, write::GzEncoder};
    use net::async_runtime::{init_async_runtime, spawn_task};
    use tar::{EntryType, Header};

    use super::*;

    #[test]
    fn a_version_gets_another_chance() {
        let folder =
            std::env::temp_dir().join(format!("rustybrowser-tries-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        for name in [COMPLETE].into_iter().chain(TRIES) {
            assert!(!folder.join(COMPLETE).exists() || versions::is_usable(&folder));
            File::create(folder.join(name)).unwrap();
        }
        assert!(!versions::is_usable(&folder) && is_there(&folder));
        let last_try = File::create(folder.join(TRIES[2])).unwrap();
        let long = TIME_TO_TRY_AGAIN + Duration::from_secs(1);
        // Also if the clock was wrong.
        for time in [SystemTime::now() - long, SystemTime::now() + long] {
            last_try.set_modified(time).unwrap();
            assert!(!is_there(&folder));
        }

        let updates = Updates {
            program: PathBuf::new(),
            folder: PathBuf::new(),
            source: Source {
                releases: String::new(),
                key: Vec::new(),
            },
            own: Some(folder.clone()),
            is_ready: AtomicBool::new(false),
            has_news: AtomicBool::new(false),
            starts_again: Mutex::new(false),
        };
        assert!(!versions::is_usable(&folder));
        updates.was_no_try();
        assert!(versions::is_usable(&folder) && !folder.join(TRIES[0]).exists());
        assert!(!folder.join(WORKED).exists());
        updates.works();
        // Now that it has worked, it's loaded again at once.
        for name in TRIES {
            assert!(is_there(&folder));
            File::create(folder.join(name)).unwrap();
        }
        assert!(!is_there(&folder));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn slow_lookups_of_pages_dont_hold_up_an_update() {
        // Dropping it would wait for the threads.
        std::mem::forget(init_async_runtime());
        // As many as there are.
        spawn_task(async {
            for _ in 0..512 {
                tokio::task::spawn_blocking(|| thread::sleep(Duration::from_secs(60)));
            }
        });
        let server = TcpListener::bind("localhost:0").unwrap();
        let address = format!("http://localhost:{}", server.local_addr().unwrap().port());
        thread::spawn(move || {
            let mut connection = server.accept().unwrap().0;
            let _ = connection.read(&mut [0; 1000]).unwrap();
            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ntext";
            connection.write_all(answer).unwrap();
            thread::sleep(Duration::from_secs(60));
        });
        let mut text = Vec::new();
        download(&address, 4, Duration::from_secs(10), &mut text).unwrap();
        assert_eq!(text, b"text");
    }

    #[test]
    fn a_release_without_the_whole_program_is_refused() {
        let folder = std::env::temp_dir().join(format!("rustybrowser-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let program = versions::program(Path::new("RustyBrowser/files"));
        let elsewhere = versions::program(Path::new("RustyBrowser"));
        for (path, kind, is_whole) in [
            (&program, EntryType::Regular, true),
            (&program, EntryType::Symlink, false),
            (&elsewhere, EntryType::Regular, false),
        ] {
            let archive = folder.join("archive");
            let file = GzEncoder::new(File::create(&archive).unwrap(), Compression::fast());
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(0);
            let mut builder = tar::Builder::new(file);
            builder.append_data(&mut header, path, io::empty()).unwrap();
            builder.into_inner().unwrap().finish().unwrap();
            let place = folder.join("place");
            fs::create_dir(&place).unwrap();
            assert_eq!(
                unpack(&archive, &place).is_ok(),
                is_whole,
                "{path:?} {kind:?}"
            );
            fs::remove_dir_all(&place).unwrap();
        }
        fs::remove_dir_all(folder).unwrap();
    }
}
