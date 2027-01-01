//! Makes the filter lists ready for the program. On Windows, also puts the libraries that draw
//! through Direct3D next to it.

use std::fs;
use std::path::PathBuf;

use adblock::Engine;
use adblock::lists::{FilterSet, ParseOptions};

// Only here so that cargo builds the libraries before it runs this.
#[cfg(windows)]
use mozangle as _;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    prepare_lists();
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() == "macos" {
        put_in_information();
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc" {
        // As much room for the first thread as the others have. Windows only gives it 1 MB otherwise.
        println!("cargo::rustc-link-arg-bin=rustybrowser=/STACK:16777216");
    }
    #[cfg(windows)]
    windows::copy_drawing_libraries();
}

/// macOS ends a program that uses the camera without saying why. After an update, the program is no
/// longer in the app, which has this in a file.
fn put_in_information() {
    println!("cargo::rerun-if-changed=src/Info.plist");
    let file = std::path::absolute("src/Info.plist").unwrap();
    let section = format!("-Wl,-sectcreate,__TEXT,__info_plist,{}", file.display());
    println!("cargo::rustc-link-arg-bin=rustybrowser={section}");
}

/// Reading the lists takes a tenth of a second, and what comes out of it only a few milliseconds.
fn prepare_lists() {
    let mut rules = FilterSet::new(false);
    for list in ["lists/easylist.txt", "lists/easyprivacy.txt"] {
        println!("cargo::rerun-if-changed={list}");
        rules.add_filter_list(fs::read_to_string(list).unwrap(), ParseOptions::default());
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let engine = Engine::new_with_filter_set(rules).serialize();
    fs::write(out.join("lists.bin"), engine).unwrap();
}

#[cfg(windows)]
mod windows {
    use std::fs;
    use std::path::{Path, PathBuf};

    pub fn copy_drawing_libraries() {
        let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        let build = out.ancestors().find(|folder| folder.ends_with("build"));
        let build = build.expect("cargo's output should be in a folder named build");
        // The program ends up in the folder that contains `build`.
        let program = build.parent().unwrap();

        // Cargo doesn't tell where a dependency's output is, and it differs between versions of
        // cargo. After an update of the dependency there can also be an older one.
        let mut found = Vec::new();
        for entry in fs::read_dir(build).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().starts_with("mozangle") {
                find("libEGL.dll", &entry.path(), &mut found);
            }
        }
        let newest = found
            .iter()
            .max_by_key(|file| file.metadata().unwrap().modified().unwrap())
            .expect("mozangle should have built libEGL.dll");

        for library in ["libEGL.dll", "libGLESv2.dll"] {
            let from = newest.with_file_name(library);
            println!("cargo::rerun-if-changed={}", from.display());
            fs::copy(from, program.join(library)).unwrap();
        }
    }

    fn find(name: &str, folder: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                find(name, &path, found);
            } else if path.ends_with(name) {
                found.push(path);
            }
        }
    }
}
