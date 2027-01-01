/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(unsafe_code)]
#![deny(clippy::unwrap_used)]
#![deny(clippy::panic)]

#[macro_use]
mod tracing;

mod answers;
mod blob_tokens;
mod broadcastchannel;
mod browsingcontext;
mod canvases;
pub mod captures;
mod claims;
pub mod connections;
pub mod downloads;
pub mod questions;
mod constellation;
mod constellation_webview;
mod display_lists;
mod embedder;
mod embedder_messages;
mod event_loop;
mod font_messages;
pub mod dates;
mod finding;
mod gate;
mod given_loads;
pub mod icons;
mod logging;
pub mod logins;
pub mod passkeys;
pub mod permissions;
mod page_answers;
mod page_loads;
#[cfg(feature = "multiprocess")]
mod page_log;
mod paint_messages;
mod pipeline;
mod ports;
mod posted_data;
mod private_answers;
#[cfg(feature = "multiprocess")]
mod process_manager;
#[cfg(feature = "multiprocess")]
mod process_starts;
#[cfg(feature = "multiprocess")]
mod sandboxing;
mod screenshot_readiness_request;
mod serviceworker;
mod session_history;
pub mod sounds;
mod site;
pub mod slot;
pub mod spelling;

/// When the window runs this in a tab, the page that is on its way there stops too.
pub const STOP: &str = "window.stop()";

/// When the window loads an address with this header, it becomes a file, and the page stays. The header
/// isn't sent.
pub const SAVE: &str = "x-rustybrowser-save";

/// When the window loads an address with this header, the tab shows the text that the server sends. The
/// header isn't sent.
pub const SOURCE: &str = "x-rustybrowser-source";

/// When the window loads an address with this header, the person has typed it, so no website has sent
/// them there. The header isn't sent.
pub const TYPED: &str = "x-rustybrowser-typed";

/// The title of a tab starts with this if its page couldn't be loaded. Pages can't have it in theirs.
pub const FAILED: char = '\0';

pub use crate::constellation::{Constellation, InitialConstellationState};
pub use crate::embedder::ConstellationToEmbedderMsg;
pub use crate::event_loop::EventLoop;
#[cfg(feature = "multiprocess")]
pub use crate::event_loop::NewScriptEventLoopProcessInfo;
pub use crate::logging::{FromEmbedderLogger, FromScriptLogger};
pub use crate::paint_messages::set_memory;
#[cfg(feature = "multiprocess")]
pub use crate::sandboxing::{UnprivilegedContent, content_process_sandbox_profile};
