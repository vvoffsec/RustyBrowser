//! Lets the real browser update itself from a server of this test:
//!
//!     cargo test --features test-updates --test updates
//!
//! This program also plays the newer version. It has a `main` of its own for that.

use std::env::consts::{ARCH, EXE_SUFFIX, OS};
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
use flate2::{Compression, write::GzEncoder};

/// Longer than anything here takes on a slow computer.
const LONG: Duration = Duration::from_secs(120);

/// Where the newer version writes that it was started.
const NOTES: &str = "TEST_NOTES";

fn main() {
    // The start program names itself to what it starts.
    if std::env::var_os("RUSTYBROWSER_START").is_some() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let notes = File::options()
            .append(true)
            .open(std::env::var_os(NOTES).unwrap());
        return writeln!(notes.unwrap(), "started {}", args.join(" ")).unwrap();
    }
    if !std::env::args().any(|arg| arg == "--list") {
        the_browser_updates_itself();
        println!("the browser updates itself: ok");
    }
}

struct Release {
    text: Vec<u8>,
    archive: Vec<u8>,
    /// Locked once the archive is asked for, as if somebody opened the version just then.
    window: Option<File>,
}

/// The files of the test, and the servers' side.
struct Stage {
    folder: PathBuf,
    versions: PathBuf,
    release: Arc<Mutex<Release>>,
    /// The paths that the browser has asked for.
    asked: Arc<Mutex<Vec<String>>>,
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Stage {
    /// Changes the environment, so there can only be one.
    fn new(keys: &Keys) -> Self {
        let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(std::process::id().to_string());
        let data = folder.join(if OS == "macos" {
            "Library/Application Support"
        } else {
            "data"
        });
        let versions = data.join("RustyBrowser").join("Versions");
        let programs = folder.join("programs");
        fs::create_dir_all(programs.join("files")).unwrap();
        fs::create_dir_all(&versions).unwrap();

        let browser = Path::new(env!("CARGO_BIN_EXE_rustybrowser"));
        copy(
            Path::new(env!("CARGO_BIN_EXE_start")),
            &programs.join(format!("start{EXE_SUFFIX}")),
        );
        // Windows also needs the libraries that draw.
        let libraries = fs::read_dir(browser.parent().unwrap()).unwrap();
        let libraries = libraries
            .map(|file| file.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "dll"));
        for file in libraries.chain([browser.into()]) {
            copy(
                &file,
                &programs.join("files").join(file.file_name().unwrap()),
            );
        }

        let release = Release {
            text: Vec::new(),
            archive: Vec::new(),
            window: None,
        };
        let (release, asked) = (Arc::new(Mutex::new(release)), Arc::default());
        let server = serve(&release, &asked);
        let key = folder.join("key");
        fs::write(&key, keys.public()).unwrap();
        fs::write(folder.join("notes"), "").unwrap();
        for (name, value) in [
            ("HOME", &folder),
            ("XDG_DATA_HOME", &data),
            ("LOCALAPPDATA", &data),
            (NOTES, &folder.join("notes")),
            ("TEST_KEY", &key),
            ("TEST_RELEASES", &server.into()),
        ] {
            // SAFETY: the threads of the server don't use the environment.
            unsafe { std::env::set_var(name, value) };
        }
        // SAFETY: as above.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
        Self {
            folder,
            versions,
            release,
            asked,
        }
    }

    fn start(&self) -> Running {
        Running(self.command().spawn().unwrap())
    }

    fn command(&self) -> Command {
        let program = self
            .folder
            .join("programs")
            .join(format!("start{EXE_SUFFIX}"));
        let mut command = Command::new(program);
        command.arg("about:blank");
        command
    }

    /// As if the last start had been a while ago.
    fn pass_time(&self) {
        for version in ["0.1.1", "0.1.2", "0.1.3"] {
            for name in ["first-try", "second-try", "third-try"] {
                let file = File::options()
                    .write(true)
                    .open(self.place(version).join(name));
                if let Ok(file) = file {
                    let minute = Duration::from_secs(60);
                    file.set_modified(SystemTime::now() - minute).unwrap();
                }
            }
        }
    }

    /// Every start of the newer version.
    fn notes(&self) -> Vec<String> {
        let notes = fs::read_to_string(self.folder.join("notes")).unwrap();
        notes.lines().map(Into::into).collect()
    }

    fn times_asked(&self, path: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|it| *it == path).count()
    }

    fn place(&self, version: &str) -> PathBuf {
        self.versions.join(version)
    }

    /// The browser that came with the start program ends when this is dropped.
    fn wait_for_old_browser(&self) {
        let before = self.times_asked("/latest/download/update");
        let _browser = self.start();
        wait("the old browser doesn't look for updates", || {
            self.times_asked("/latest/download/update") > before
        });
        // Long enough to load the archive too.
        thread::sleep(Duration::from_secs(3));
        // On Windows, the browser isn't the process that this test has started.
        #[cfg(windows)]
        end_browser();
    }
}

#[cfg(windows)]
fn end_browser() {
    let _ = Command::new("taskkill")
        .args(["/F", "/IM", "rustybrowser.exe"])
        .status();
}

fn copy(from: &Path, to: &Path) {
    if fs::hard_link(from, to).is_err() {
        fs::copy(from, to).unwrap();
    }
}

fn wait(problem: &str, mut is_done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_done() {
        assert!(start.elapsed() < LONG, "{problem}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn serve(release: &Arc<Mutex<Release>>, asked: &Arc<Mutex<Vec<String>>>) -> String {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", server.local_addr().unwrap());
    let (release, asked) = (release.clone(), asked.clone());
    thread::spawn(move || {
        for connection in server.incoming() {
            // Browsers may open a connection and not use it.
            let _ = answer(connection.unwrap(), &release.lock().unwrap(), &asked);
        }
    });
    address
}

/// The archive comes from another address, as on GitHub.
fn answer(
    mut connection: TcpStream,
    release: &Release,
    asked: &Mutex<Vec<String>>,
) -> Result<(), Box<dyn Error>> {
    let reader = BufReader::new(connection.try_clone()?);
    let lines = reader.lines().map_while(Result::ok);
    let head: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
    let path = head
        .first()
        .and_then(|line| line.split(' ').nth(1))
        .ok_or("no request")?;
    let (status, data) = match path {
        "/latest/download/update" => ("200 OK", &release.text),
        "/archive" => ("200 OK", &release.archive),
        _ => ("302 Found\r\nLocation: /archive", &Vec::new()),
    };
    if path == "/archive"
        && let Some(window) = &release.window
    {
        window.lock_shared()?;
    }
    asked.lock().unwrap().push(path.into());
    let size = data.len();
    write!(
        connection,
        "HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
    )?;
    Ok(connection.write_all(data)?)
}

struct Keys(PqdsaKeyPair, Ed25519KeyPair);

impl Keys {
    fn new(seed: u8) -> Self {
        Self(
            PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[seed; 32]).unwrap(),
            Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap(),
        )
    }

    fn public(&self) -> Vec<u8> {
        [self.0.public_key().as_ref(), self.1.public_key().as_ref()].concat()
    }

    /// A release with this program in the place of the browser.
    fn release(&self, version: &str) -> Release {
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        // As in a real release: no special entry for a program with holes.
        archive.sparse(false);
        let own = std::env::current_exe().unwrap();
        for name in [format!("files/rustybrowser{EXE_SUFFIX}"), "other".into()] {
            let path = Path::new("RustyBrowser").join(name);
            archive.append_path_with_name(&own, path).unwrap();
        }
        self.sign(version, archive.into_inner().unwrap().finish().unwrap())
    }

    fn sign(&self, version: &str, archive: Vec<u8>) -> Release {
        let hash = digest(&SHA256, &archive);
        let hash: String = hash
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let text = format!(
            "RustyBrowser {version}\n{ARCH}-{OS} {} {hash}",
            archive.len()
        );
        let mut signature = vec![0; 4627];
        self.0.sign(text.as_bytes(), &mut signature).unwrap();
        let ed25519 = self.1.sign(text.as_bytes());
        let text = [text.as_bytes(), b"\n\n", &signature, ed25519.as_ref()].concat();
        Release {
            text,
            archive,
            window: None,
        }
    }
}

fn the_browser_updates_itself() {
    let keys = Keys::new(1);
    let stage = Stage::new(&keys);
    let set = |release| *stage.release.lock().unwrap() = release;
    // Left from before. Two of them have worked, and another window still uses one.
    for version in ["0.0.6", "0.0.7", "0.0.8", "0.0.9"] {
        fs::create_dir(stage.place(version)).unwrap();
        File::create(stage.place(version).join("complete")).unwrap();
    }
    for version in ["0.0.6", "0.0.7"] {
        File::create(stage.place(version).join("worked")).unwrap();
    }
    let in_use = File::create(stage.place("0.0.8").join("in-use")).unwrap();
    in_use.lock_shared().unwrap();

    // Signed by somebody else, and older than the browser. The archive isn't even loaded.
    set(Keys::new(2).release("0.1.1"));
    stage.wait_for_old_browser();
    set(keys.release("0.0.10"));
    stage.wait_for_old_browser();
    assert_eq!(stage.times_asked("/archive"), 0);
    let is_there = |version| stage.place(version).join("complete").exists();
    assert!(!stage.place("0.0.6").exists() && !stage.place("0.0.9").exists());
    assert!(is_there("0.0.7") && is_there("0.0.8"));

    // Not the file that was signed.
    let mut changed = keys.release("0.1.1");
    changed.archive[1000] ^= 1;
    set(changed);
    let browser = stage.start();
    wait("the archive wasn't loaded", || {
        stage.times_asked("/archive") == 1
    });
    thread::sleep(Duration::from_secs(5));
    let nothing_is_left = || {
        assert!(!stage.place("0.1.1").exists());
        assert!(!stage.versions.join("download").exists());
        assert_eq!(stage.notes(), [""; 0]);
    };
    nothing_is_left();
    drop(browser);
    #[cfg(windows)]
    end_browser();

    // Signed, but it can't be unpacked.
    set(keys.sign("0.1.1", Vec::new()));
    stage.wait_for_old_browser();
    assert_eq!(stage.times_asked("/archive"), 2);
    nothing_is_left();

    // The browser closes and starts the new version, as after a click on the button.
    set(keys.release("0.1.1"));
    let mut browser = stage.start();
    wait("the new version didn't start", || stage.notes().len() == 1);
    // Tabs don't come back.
    assert_eq!(stage.notes(), ["started "]);
    wait("the old version still runs", || {
        browser.0.try_wait().unwrap().is_some()
    });
    assert!(!stage.place("0.1.1").join("other").exists());
    assert!(!stage.versions.join("download").exists());

    // This one never says that it works, so it gets only two more tries. Somebody opens the old browser
    // itself for one of them.
    stage.pass_time();
    let old = format!("programs/files/rustybrowser{EXE_SUFFIX}");
    let old = Command::new(stage.folder.join(old))
        .arg("about:blank")
        .spawn();
    let old = Running(old.unwrap());
    wait("the old version ran", || stage.notes().len() == 2);
    drop(old);
    stage.pass_time();
    let browser = stage.start();
    wait("there was no last try", || stage.notes().len() == 3);
    drop(browser);
    stage.pass_time();
    assert_eq!(stage.notes()[1..], ["started about:blank"; 2]);
    stage.wait_for_old_browser();
    assert_eq!(stage.notes().len(), 3);

    // A day later, it gets another chance.
    let last_try = File::create(stage.place("0.1.1").join("third-try")).unwrap();
    let day = Duration::from_secs(24 * 60 * 60 + 1);
    last_try.set_modified(SystemTime::now() - day).unwrap();
    drop(last_try);
    // But not if somebody opens it during the download, or if that fails.
    let old_file = stage.place("0.1.1").join("old-file");
    File::create(&old_file).unwrap();
    let mut release = keys.release("0.1.1");
    release.window = Some(File::create(stage.place("0.1.1").join("in-use")).unwrap());
    set(release);
    let loads = stage.times_asked("/archive");
    stage.wait_for_old_browser();
    let mut changed = keys.release("0.1.1");
    changed.archive[1000] ^= 1;
    set(changed);
    stage.wait_for_old_browser();
    assert_eq!(stage.times_asked("/archive"), loads + 2);
    assert!(old_file.exists());
    set(keys.release("0.1.1"));
    let browser = stage.start();
    wait("it wasn't loaded again", || stage.notes().len() == 4);
    assert!(!old_file.exists());
    drop(browser);
    for count in [5, 6] {
        stage.pass_time();
        let _browser = stage.start();
        wait("there was no other try", || stage.notes().len() == count);
    }
    stage.pass_time();

    // The old one brings the next version. While that runs in another window, no start counts.
    set(keys.release("0.1.2"));
    let browser = stage.start();
    wait("the next version didn't start", || stage.notes().len() == 7);
    drop(browser);
    let window = File::create(stage.place("0.1.2").join("runs")).unwrap();
    window.lock_shared().unwrap();
    for count in 8..12 {
        stage.pass_time();
        let _browser = stage.start();
        wait("it didn't start again", || stage.notes().len() == count);
    }
    drop(window);
    assert!(!stage.place("0.1.2").join("second-try").exists());

    // The real browser as a newer version. A start only counts as good once it has looked for updates,
    // because it could crash before it has loaded the fix. That there is no update doesn't matter. Until
    // then, further windows don't count as failed starts.
    let place = stage.place("0.1.3");
    fs::create_dir(&place).unwrap();
    for file in fs::read_dir(stage.folder.join("programs/files")).unwrap() {
        let file = file.unwrap();
        copy(&file.path(), &place.join(file.file_name()));
    }
    File::create(place.join("complete")).unwrap();
    let mut slow = stage.release.lock().unwrap();
    let browser = stage.start();
    thread::sleep(Duration::from_secs(20));
    assert!(place.join("in-use").exists());
    assert!(place.join("first-try").exists() && !place.join("worked").exists());
    stage.pass_time();
    let window = stage.start();
    thread::sleep(Duration::from_secs(3));
    assert!(!place.join("second-try").exists());
    drop(window);
    *slow = Keys::new(2).release("0.1.4");
    drop(slow);
    wait("the version doesn't count as good", || {
        place.join("worked").exists() && !place.join("first-try").exists()
    });
    drop(browser);
    #[cfg(windows)]
    end_browser();

    // An older window removes this version just when it starts.
    let count = stage.notes().len();
    let in_use = File::options()
        .write(true)
        .open(place.join("in-use"))
        .unwrap();
    in_use.lock().unwrap();
    let browser = stage.start();
    thread::sleep(Duration::from_secs(3));
    assert_eq!(stage.notes().len(), count);
    fs::remove_file(place.join("complete")).unwrap();
    drop(in_use);
    wait("no other version started", || stage.notes().len() > count);
    drop(browser);

    // This version has no program, and nobody reads what the start program says about that.
    fs::create_dir(stage.place("0.1.4")).unwrap();
    File::create(stage.place("0.1.4").join("complete")).unwrap();
    let count = stage.notes().len();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let browser = Running(stage.command().stderr(writer).spawn().unwrap());
    wait("the version before it didn't start", || {
        stage.notes().len() > count
    });
    drop(browser);

    // On Windows, a program that has just ended can't always be removed yet.
    let _ = fs::remove_dir_all(&stage.folder);
}
