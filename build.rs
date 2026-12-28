//! On Windows, puts the libraries that draw through Direct3D next to the program.

// Only here so that cargo builds the libraries before it runs this.
#[cfg(windows)]
use mozangle as _;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    #[cfg(windows)]
    windows::copy_drawing_libraries();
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
