/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

fn main() {
    println!("cargo:rerun-if-changed=src/module_stencil.cpp");
    assert!(
        std::env::var_os("CARGO_FEATURE_DEBUGMOZJS").is_none(),
        "src/module_stencil.cpp only fits the release build of the engine"
    );
    cc::Build::new()
        .cpp(true)
        .std("c++14")
        .file("src/module_stencil.cpp")
        .compile("module_stencil");
}
