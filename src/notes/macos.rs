//! macOS only shows notes of programs that it knows as a bundle, and the browser can run outside of
//! one.

use super::{Reply, Shown};

pub struct System;

impl System {
    pub fn new(_: &Reply) -> Option<Self> {
        None
    }

    pub fn show(&mut self, _: Shown) -> bool {
        false
    }
}
