//! On Windows, puts the libraries that draw through Direct3D next to the program.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    #[cfg(windows)]
    copy_drawing_libraries();
}

/// The libraries come from the `mozangle` crate. It's a build dependency only so that cargo builds
/// it before running this.
#[cfg(windows)]
fn copy_drawing_libraries() {
    use std::path::PathBuf;

    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let build = out.ancestors().find(|folder| folder.ends_with("build"));
    let build = build.expect("cargo's output should be in a folder named build");
    // The program ends up in the folder that contains `build`.
    let program = build.parent().unwrap();

    // Cargo doesn't tell where a dependency's output is. After an update there can be older ones.
    let mozangle = std::fs::read_dir(build)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("out"))
        .filter(|out| out.to_string_lossy().contains("mozangle-"))
        .filter_map(|out| {
            Some((
                out.join("libEGL.dll").metadata().ok()?.modified().ok()?,
                out,
            ))
        })
        .max()
        .expect("mozangle should have built libEGL.dll")
        .1;

    for library in ["libEGL.dll", "libGLESv2.dll"] {
        println!(
            "cargo::rerun-if-changed={}",
            mozangle.join(library).display()
        );
        std::fs::copy(mozangle.join(library), program.join(library)).unwrap();
    }
}
