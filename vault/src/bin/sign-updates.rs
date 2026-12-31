//! Makes the key for updates of the browser, and signs releases with it. Only the people who make
//! RustyBrowser need this. See `docs/updates.md` beside `vault`.

use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair, ML_DSA_87_SIGNING, PqdsaKeyPair};
use rustybrowser_vault::crypto::{self, PasswordCost, normalized, password_key, random_array};
use rustybrowser_vault::harden;
use rustybrowser_vault::recovery::RecoveryCode;
use rustybrowser_vault::secret::{Key, SecretString};
use rustybrowser_vault::strength::{self, Strength};

#[path = "../../../src/updates/signed.rs"]
mod signed;
#[path = "../../../src/versions.rs"]
#[allow(dead_code)]
mod versions;

use signed::{ML_DSA_SIGNATURE, Update};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const HELP: &str = "\
sign-updates make KEY PUBLIC               makes a new key, and shows its recovery code
sign-updates restore KEY PUBLIC            makes the key file again from the recovery code
sign-updates sign KEY PUBLIC 1.2.3 FOLDER  signs the archives of this version in the folder

KEY is the file with the secret key, and PUBLIC is src/updates/public-key. The signature goes into
the file `update` in the folder.";

/// Each release has an archive for all of these.
const SYSTEMS: [&str; 4] = [
    "x86_64-windows",
    "x86_64-linux",
    "aarch64-macos",
    "x86_64-macos",
];

/// Says what an encrypted key file is, so that nothing else can be taken for one.
const CONTEXT: &[u8] = b"RustyBrowser: key for updates, version 1";

/// Four times the least for a vault, because a thief of this key could reach everyone.
const COST: PasswordCost = PasswordCost {
    memory_kib: 1024 * 1024,
    ..PasswordCost::MINIMUM
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    harden::protect_process()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["make" | "restore", key, _] if Path::new(key).exists() => {
            Err("there is a key already, and it must not be lost".into())
        }
        ["make", _, public] if !old_public(public)?.is_empty() => {
            Err("there is a public key already, and browsers know it".into())
        }
        ["make", key, public] => {
            let code = RecoveryCode::generate();
            println!(
                "Write these words down on paper, in this order. Whoever has them can sign updates.\n"
            );
            for (place, word) in code.words().reveal().split(' ').enumerate() {
                println!("{:2}. {word}", place + 1);
            }
            for place in [4, 13, 22] {
                while !code.confirms(place, ask(&format!("\nWord {place}: "))?.reveal()) {
                    println!("That isn't the word.");
                }
            }
            // The words must not stay on the screen, or above it.
            clear_screen();
            save(&code, key, public)
        }
        ["restore", key, public] => {
            let code =
                RecoveryCode::parse(ask("The 24 words, with spaces between them: ")?.reveal())?;
            save(&code, key, public)
        }
        ["sign", key, public, version, folder] => sign(key, public, version, Path::new(folder)),
        _ => Err(HELP.into()),
    }
}

/// Both keys come from the recovery code, so there is only one secret to keep.
struct Keys {
    ml_dsa: PqdsaKeyPair,
    ed25519: Ed25519KeyPair,
}

impl Keys {
    fn new(code: &RecoveryCode) -> Result<Self> {
        let seed = |purpose| -> Key { code.backup_key().derive(purpose) };
        Ok(Self {
            ml_dsa: PqdsaKeyPair::from_seed(
                &ML_DSA_87_SIGNING,
                seed("updates: ML-DSA-87").bytes(),
            )?,
            ed25519: Ed25519KeyPair::from_seed_unchecked(seed("updates: Ed25519").bytes())?,
        })
    }

    fn public(&self) -> Vec<u8> {
        let (ml_dsa, ed25519) = (self.ml_dsa.public_key(), self.ed25519.public_key());
        [ml_dsa.as_ref(), ed25519.as_ref()].concat()
    }

    fn sign(&self, text: &[u8]) -> Result<Vec<u8>> {
        let mut signature = vec![0; ML_DSA_SIGNATURE];
        self.ml_dsa.sign(text, &mut signature)?;
        signature.extend_from_slice(self.ed25519.sign(text).as_ref());
        Ok(signature)
    }
}

/// Empty if there is none yet, as in the repository at first.
fn old_public(path: &str) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

fn save(code: &RecoveryCode, key: &str, public: &str) -> Result<()> {
    let (old, new) = (old_public(public)?, Keys::new(code)?.public());
    if !old.is_empty() && old != new {
        return Err("these words belong to another key than the public one".into());
    }
    let password = loop {
        let password = ask("A new password for the key: ")?;
        if let Strength::Weak(problem) = strength::judge(&password) {
            println!("{problem}");
        } else if ask("The same password again: ")? == password {
            break password;
        } else {
            println!("They aren't the same.");
        }
    };
    let salt: [u8; 16] = random_array();
    let sealed = crypto::seal(
        &password_key(&normalized(&password), &salt, COST)?,
        CONTEXT,
        code.words().reveal().as_bytes(),
    );
    // An old key is never overwritten.
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(key)?;
    file.write_all(&[&salt[..], &sealed].concat())?;
    file.sync_all()?;
    fs::write(public, new)?;
    println!("The secret key is in {key}, and the public one in {public}.");
    Ok(())
}

fn sign(key: &str, public: &str, version: &str, folder: &Path) -> Result<()> {
    let public = fs::read(public)?;
    let mut text = format!("RustyBrowser {version}");
    for system in SYSTEMS {
        let file = folder.join(format!("rustybrowser-{version}-{system}.tar.gz"));
        let data = fs::read(&file).map_err(|error| format!("{}: {error}", file.display()))?;
        let hash: String = (crypto::sha256(&data).iter())
            .map(|byte| format!("{byte:02x}"))
            .collect();
        text += &format!("\n{system} {} {hash}", data.len());
    }
    println!("{text}\n");

    let sealed = fs::read(key)?;
    let (salt, sealed) = sealed.split_first_chunk().ok_or("this isn't a key file")?;
    let password = ask("The password of the key: ")?;
    let words = crypto::open(
        &password_key(&normalized(&password), salt, COST)?,
        CONTEXT,
        sealed,
    )?;
    let code = RecoveryCode::parse(str::from_utf8(words.reveal())?)?;
    let signature = Keys::new(&code)?.sign(text.as_bytes())?;
    let update = [text.as_bytes(), b"\n\n", &signature].concat();
    // As the browser reads it.
    if !(SYSTEMS.iter()).all(|system| Update::read(&update, &public, system).is_some()) {
        return Err(
            "the browser wouldn't take this. Does the public key belong to this key?".into(),
        );
    }
    let out = folder.join("update");
    fs::write(&out, update)?;
    println!("Signed: {}", out.display());
    Ok(())
}

/// Also what is above the part that can be seen.
fn clear_screen() {
    // The old console of Windows prints such codes instead of obeying them, unless it's told to.
    #[cfg(windows)]
    // SAFETY: the calls fail if there is no terminal, and `mode` outlives them.
    unsafe {
        use windows_sys::Win32::System::Console::{
            ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
            SetConsoleMode,
        };
        let output = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0;
        if GetConsoleMode(output, &mut mode) != 0 {
            SetConsoleMode(output, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
        }
    }
    println!("\x1b[2J\x1b[3J\x1b[H");
}

/// Reads a line, without showing it if there is a terminal.
fn ask(question: &str) -> Result<SecretString> {
    print!("{question}");
    io::stdout().flush()?;
    let shown = show_typing(None);
    // Never grows, which would leave a copy behind.
    let mut line = String::with_capacity(4096);
    let result = io::stdin().read_line(&mut line);
    show_typing(shown);
    println!();
    if result? == 0 {
        return Err("nothing was typed".into());
    }
    line.truncate(line.trim_end_matches(['\r', '\n']).len());
    Ok(SecretString::new(line))
}

/// Hides what is typed, and returns the settings from before. With those, it puts them back.
#[cfg(unix)]
fn show_typing(settings: Option<libc::termios>) -> Option<libc::termios> {
    // SAFETY: both calls only use the settings, which outlive them. All zeros are valid ones.
    unsafe {
        let mut now: libc::termios = std::mem::zeroed();
        if let Some(settings) = settings {
            libc::tcsetattr(0, libc::TCSANOW, &settings);
        } else if libc::tcgetattr(0, &mut now) == 0 {
            let before = now;
            now.c_lflag &= !libc::ECHO;
            libc::tcsetattr(0, libc::TCSANOW, &now);
            return Some(before);
        }
    }
    None
}

#[cfg(windows)]
fn show_typing(settings: Option<u32>) -> Option<u32> {
    use windows_sys::Win32::System::Console::{
        ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };

    // SAFETY: the calls fail if there is no terminal, and only use the settings, which outlive them.
    unsafe {
        let input = GetStdHandle(STD_INPUT_HANDLE);
        let mut now = 0;
        if let Some(settings) = settings {
            SetConsoleMode(input, settings);
        } else if GetConsoleMode(input, &mut now) != 0 {
            SetConsoleMode(input, now & !ENABLE_ECHO_INPUT);
            return Some(now);
        }
    }
    None
}
