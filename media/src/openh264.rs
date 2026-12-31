//! Gets OpenH264, the library that decodes H.264 on Linux. Cisco pays the patent license, but only
//! for the file that it has built itself and that each computer gets from Cisco. So the browser
//! neither contains the library nor builds it. It downloads the file when a page needs it for the
//! first time, and only accepts the one that it knows the hash of.

use std::env;
use std::error::Error;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use aws_lc_rs::digest::{SHA256, digest};
use http_body_util::{BodyExt, Limited};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use log::warn;
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
use rustls::crypto::aws_lc_rs::default_provider;

/// Cisco's file for this kind of processor, and the SHA-256 of what is packed in it. Two projects
/// have published the same hashes: Ruffle, in `video/external/src/decoder/openh264.rs`, and
/// openh264-rs, in `openh264-sys2/src/blobs/hashes-2.7.0.txt`.
const KNOWN: Option<(&str, &str)> = if cfg!(target_arch = "x86_64") {
    Some((
        "libopenh264-2.7.0-linux64.8.so",
        "1522f873a482923c5ec018a4415e1866898197528828c50f90fd300c94620df3",
    ))
} else if cfg!(target_arch = "aarch64") {
    Some((
        "libopenh264-2.7.0-linux-arm64.8.so",
        "9ac664b0154fd0868491c2a904397b8a05779874c0603b8b1f16ad15de1ffd82",
    ))
} else {
    None
};

pub const IS_THERE: bool = KNOWN.is_some();

/// Cisco's license asks for a way to turn it off. A page process has this from the browser process,
/// as it was when the page process started.
static IS_ON: AtomicBool = AtomicBool::new(true);

pub fn switch(is_on: bool) {
    IS_ON.store(is_on, Ordering::Relaxed);
}

pub fn is_on() -> bool {
    IS_THERE && IS_ON.load(Ordering::Relaxed)
}

/// In bytes. The real files have about one or two million, but nobody has published the numbers.
const MOST_PACKED: usize = 4 << 20;
const MOST_UNPACKED: u64 = 16 << 20;
const LONGEST_DOWNLOAD: Duration = Duration::from_secs(60);
/// How long to wait after a download that failed.
const TRY_AGAIN: Duration = Duration::from_secs(10 * 60);

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

struct State {
    library: Option<File>,
    last_download: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State::new());

/// Gives out the library as a file in memory that nobody can change any more. This can take as long
/// as a download. Others that need the library wait for the same one.
pub fn library() -> Result<File> {
    if !is_on() {
        return Err("OpenH264 is turned off".into());
    }
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let (name, hash) = KNOWN.ok_or("Cisco has no file for this kind of processor")?;
    state.library(&folder()?, hash, || download(name))
}

impl State {
    const fn new() -> Self {
        Self {
            library: None,
            last_download: None,
        }
    }

    fn library(
        &mut self,
        folder: &Path,
        hash: &str,
        download: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<File> {
        if let Some(library) = &self.library {
            return Ok(library.try_clone()?);
        }
        let path = folder.join("libopenh264.so");
        let saved = File::open(&path).and_then(|file| read(file, MOST_UNPACKED));
        let data = match saved {
            Ok(data) if has_hash(&data, hash) => data,
            // It isn't there yet, or it's damaged or from an older version of the browser.
            _ => {
                if self
                    .last_download
                    .is_some_and(|time| time.elapsed() < TRY_AGAIN)
                {
                    return Err("the last download failed not long ago".into());
                }
                self.last_download = Some(Instant::now());
                let packed = download()?;
                let data = read(bzip2_rs::DecoderReader::new(&packed[..]), MOST_UNPACKED)?;
                if !has_hash(&data, hash) {
                    return Err("the downloaded file isn't the one that the browser knows".into());
                }
                if let Err(error) = save(folder, &path, &data) {
                    warn!("OpenH264 has to be downloaded again next time: {error}");
                }
                data
            }
        };
        let library = seal(&data)?;
        Ok(self.library.insert(library).try_clone()?)
    }
}

fn has_hash(data: &[u8], hash: &str) -> bool {
    let bytes = digest(&SHA256, data);
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        == hash
}

/// Fails if there is more than `most`.
fn read(input: impl Read, most: u64) -> io::Result<Vec<u8>> {
    let mut data = vec![];
    if input.take(most + 1).read_to_end(&mut data)? as u64 > most {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(data)
}

/// The person's local data folder has a part for the browser. The vault's backups are there too.
fn folder() -> Result<PathBuf> {
    let from = |name| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let data = from("XDG_DATA_HOME").or_else(|| Some(from("HOME")?.join(".local/share")));
    Ok(data
        .ok_or("there's no folder for the person's data")?
        .join("RustyBrowser/OpenH264"))
}

/// Another browser can do the same at the same time, so each writes a file of its own first.
fn save(folder: &Path, path: &Path, data: &[u8]) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    fs::set_permissions(folder, Permissions::from_mode(0o700))?;
    let new_path = folder.join(format!("new-{}", std::process::id()));
    // A browser with the same number may have crashed here.
    let _ = fs::remove_file(&new_path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new_path)?;
    let result = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&new_path, path));
    if result.is_err() {
        let _ = fs::remove_file(&new_path);
    }
    result
}

/// Copies the checked bytes into memory, so that no other program can change them before they're
/// used, as it could with the file on the disk.
fn seal(data: &[u8]) -> io::Result<File> {
    let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
    let mut file = File::from(memfd_create("openh264", flags)?);
    file.write_all(data)?;
    let seals = SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL;
    fcntl_add_seals(&file, seals)?;
    Ok(file)
}

/// The request has nothing in it that tells about the browser, the person or the page.
fn download(name: &str) -> Result<Vec<u8>> {
    let address = format!("https://ciscobinary.openh264.org/{name}.bz2").parse()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(default_provider())?
            .https_only()
            .enable_http1()
            .build();
        let client = Client::builder(TokioExecutor::new()).build::<_, String>(connector);
        let load = async {
            let response = client.get(address).await?;
            if response.status() != 200 {
                return Err(format!("the server answered with {}", response.status()).into());
            }
            Ok(Limited::new(response.into_body(), MOST_PACKED)
                .collect()
                .await?
                .to_bytes()
                .into())
        };
        tokio::time::timeout(LONGEST_DOWNLOAD, load).await?
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    use super::*;

    const LIBRARY: &[u8] = b"a library\n";
    #[rustfmt::skip]
    const PACKED: &[u8] = &[
        0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0x2b, 0x97, 0x59, 0x49, 0x00, 0x00,
        0x01, 0x51, 0x80, 0x00, 0x10, 0x40, 0x00, 0x30, 0x24, 0x10, 0x20, 0x20, 0x00, 0x31, 0x0c, 0x08,
        0x20, 0x0f, 0x28, 0xe5, 0xa2, 0x27, 0x78, 0xbb, 0x92, 0x29, 0xc2, 0x84, 0x81, 0x5c, 0xba, 0xca,
        0x48,
    ];
    const HASH: &str = "7648f2a9cab0a0bd20bee710f2bbdb30c3990031c0c745986097645b6fabfccd";

    /// An empty folder that is removed in the end.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = env::temp_dir().join(format!("rustybrowser-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn contents(file: &File) -> Vec<u8> {
        fs::read(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap()
    }

    #[test]
    fn downloads_once_and_repairs_the_file() {
        let folder = Folder::new("openh264-once");
        let path = folder.0.join("libopenh264.so");
        let downloads = Cell::new(0);
        let get = |state: &mut State| {
            state.library(&folder.0, HASH, || {
                downloads.set(downloads.get() + 1);
                Ok(PACKED.to_vec())
            })
        };
        let mut state = State::new();
        assert_eq!(contents(&get(&mut state).unwrap()), LIBRARY);
        assert_eq!(contents(&get(&mut state).unwrap()), LIBRARY);
        assert_eq!(fs::read(&path).unwrap(), LIBRARY);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&folder.0).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
        // After a restart.
        assert_eq!(contents(&get(&mut State::new()).unwrap()), LIBRARY);
        assert_eq!(downloads.get(), 1);
        fs::write(&path, "another library\n").unwrap();
        assert_eq!(contents(&get(&mut State::new()).unwrap()), LIBRARY);
        assert_eq!(fs::read(&path).unwrap(), LIBRARY);
        assert_eq!(downloads.get(), 2);
    }

    #[test]
    fn refuses_other_files_and_waits_before_the_next_download() {
        let folder = Folder::new("openh264-refused");
        let mut state = State::new();
        let wrong_hash = HASH.replace('7', "8");
        assert!(
            state
                .library(&folder.0, &wrong_hash, || Ok(PACKED.to_vec()))
                .is_err()
        );
        assert!(!folder.0.exists());
        assert!(state.library(&folder.0, HASH, || unreachable!()).is_err());
        for broken in [&PACKED[..20], b"", b"<html>"] {
            assert!(
                State::new()
                    .library(&folder.0, HASH, || Ok(broken.to_vec()))
                    .is_err()
            );
        }
    }

    #[test]
    fn nobody_can_change_the_library_in_memory() {
        let mut library = seal(LIBRARY).unwrap();
        assert!(library.write_all(b"x").is_err());
        assert!(library.set_len(0).is_err());
        let path = format!("/proc/self/fd/{}", library.as_raw_fd());
        let again = OpenOptions::new().write(true).open(path);
        assert!(again.and_then(|mut file| file.write_all(b"x")).is_err());
        assert_eq!(contents(&library), LIBRARY);
    }
}
