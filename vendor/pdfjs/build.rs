//! Makes the list of the files, so that each one can be asked for by its name.

use std::fmt::Write;
use std::path::Path;
use std::{env, fs};

fn main() {
    let folder = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("files");
    println!("cargo::rerun-if-changed={}", folder.display());
    let mut files: Vec<_> = fs::read_dir(&folder)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with("LICENSE"))
        .collect();
    files.sort();
    let mut list = String::from("match name {\n");
    for name in files {
        writeln!(list, "{name:?} => include_bytes!({:?}),", folder.join(&name)).unwrap();
    }
    list += "_ => return None,\n}";
    let target = Path::new(&env::var("OUT_DIR").unwrap()).join("files.rs");
    fs::write(target, list).unwrap();
}
