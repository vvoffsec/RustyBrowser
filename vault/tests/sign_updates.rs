//! Uses the program that signs updates as a person does.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const PASSWORD: &str = "violet tractor 81 under glass";
const SYSTEMS: [&str; 4] = [
    "x86_64-windows",
    "x86_64-linux",
    "aarch64-macos",
    "x86_64-macos",
];

/// Each of these could steal the key while the program is built. Before you add one, make sure that
/// it's worth it.
const CRATES: &str = "\
    argon2 aws-lc-rs aws-lc-sys base64ct blake2 block-buffer cc cfg-if cmake cmov cobs \
    cpufeatures crypto-common ctutils digest displaydoc dunce find-msvc-tools getrandom \
    hybrid-array icu_collections icu_locale_core icu_normalizer icu_normalizer_data \
    icu_provider jobserver libc litemap pkg-config postcard potential_utf proc-macro2 quote \
    r-efi rustybrowser-vault serde serde_core serde_derive shlex smallvec stable_deref_trait \
    syn synstructure thiserror thiserror-impl tinystr typenum unicode-ident utf8_iter \
    utf_types windows-link windows-sys writeable yoke yoke-derive zerofrom zerofrom-derive \
    zeroize zerotrie zerovec zerovec-derive";

/// Types these lines, and returns whether it worked, and what the program said.
fn run(folder: &Path, args: &[&str], lines: &[&str]) -> (bool, String) {
    let mut program = start(folder, args);
    let mut input = program.stdin.take().unwrap();
    // It may end before it has read everything.
    let _ = input.write_all((lines.join("\n") + "\n").as_bytes());
    drop(input);
    let output = program.wait_with_output().unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    (output.status.success(), said)
}

fn start(folder: &Path, args: &[&str]) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_sign-updates"))
        .args(args)
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn a_key_is_made_used_and_restored() {
    let folder = tempfile::tempdir().unwrap();
    let folder = folder.path();
    let mut program = start(folder, &["make", "key", "public"]);
    let mut output = BufReader::new(program.stdout.take().unwrap());
    let mut words = Vec::new();
    while words.len() < 24 {
        let mut line = String::new();
        assert!(output.read_line(&mut line).unwrap() > 0);
        if let Some((_, word)) = line.trim().split_once(". ").filter(|_| line.len() < 20) {
            words.push(word.to_owned());
        }
    }
    let mut input = program.stdin.take().unwrap();
    let lines = [
        "wrong", &words[3], &words[12], &words[21], "short", PASSWORD, PASSWORD,
    ];
    input
        .write_all((lines.join("\n") + "\n").as_bytes())
        .unwrap();
    output.read_to_end(&mut Vec::new()).unwrap();
    assert!(program.wait().unwrap().success());

    let sign = ["sign", "key", "public", "0.2.0", "."];
    for system in SYSTEMS {
        assert!(!run(folder, &sign, &[PASSWORD]).0, "{system} isn't there");
        let archive = format!("rustybrowser-0.2.0-{system}.tar.gz");
        std::fs::write(folder.join(archive), "made up").unwrap();
    }
    assert!(
        !run(
            folder,
            &["sign", "key", "public", "0.1.0", "."],
            &[PASSWORD]
        )
        .0
    );
    assert!(!run(folder, &sign, &["not the password"]).0);
    assert!(!folder.join("update").exists());
    // It checks its own work in the way that the browser does.
    assert!(run(folder, &sign, &[PASSWORD]).0);
    assert!(folder.join("update").exists());

    let words = words.join(" ");
    let restore = |key, public| {
        let lines = [&words, PASSWORD, PASSWORD];
        run(folder, &["restore", key, public], &lines).0
    };
    assert!(!restore("key", "public"), "a key was overwritten");
    assert!(restore("key-2", "public"));
    assert!(restore("key-3", "public-2"));
    let read = |name| std::fs::read(folder.join(name)).unwrap();
    assert!(read("public") == read("public-2"));
    #[cfg(unix)]
    {
        let details = folder.join("key").metadata().unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(&details.permissions());
        assert_eq!(mode & 0o777, 0o600);
    }

    // Browsers wouldn't take updates from another key than the one they know.
    std::fs::write(folder.join("public"), [0; 2624]).unwrap();
    assert!(!run(folder, &sign, &[PASSWORD]).0);
    assert!(!restore("key-4", "public"));
    assert!(!run(folder, &["make", "key-4", "public"], &[]).0);
    assert!(read("public") == [0; 2624]);
    assert!(!folder.join("key-4").exists());
}

#[test]
fn few_crates_can_reach_the_key() {
    let output = Command::new(env!("CARGO"))
        .args("tree --locked --no-default-features --features keys --target all".split(' '))
        .args("--edges normal,build --prefix none".split(' '))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let output = String::from_utf8(output.stdout).unwrap();
    let names = output.lines().filter_map(|line| line.split(' ').next());
    let crates: std::collections::BTreeSet<_> = names.collect();
    assert_eq!(crates, CRATES.split_whitespace().collect());
}
