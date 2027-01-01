//! Runs the tests of the checkpoint between page processes and the browser. They are in the files
//! below, which are a part of our changed copy of `servo-constellation`.

#![allow(dead_code)]

// Brings the list of domains that are shared by several people, such as `github.io`.
use servo as _;

#[path = "../vendor/servo-constellation/answers.rs"]
mod answers;
#[path = "../vendor/servo-constellation/blob_tokens.rs"]
mod blob_tokens;
#[path = "../vendor/servo-constellation/broadcastchannel.rs"]
mod broadcastchannel;
#[path = "../vendor/servo-constellation/captures.rs"]
mod captures;
#[path = "../vendor/servo-constellation/claims.rs"]
mod claims;
#[path = "../vendor/servo-constellation/connections.rs"]
mod connections;
#[path = "../vendor/servo-constellation/display_lists.rs"]
mod display_lists;
#[path = "../vendor/servo-constellation/downloads.rs"]
mod downloads;
#[path = "../vendor/servo-constellation/embedder_messages.rs"]
mod embedder_messages;
#[path = "../vendor/servo-constellation/finding.rs"]
mod finding;
#[path = "../vendor/servo-constellation/font_messages.rs"]
mod font_messages;
#[path = "../vendor/servo-constellation/gate.rs"]
mod gate;
#[path = "../vendor/servo-constellation/given_loads.rs"]
mod given_loads;
#[path = "../vendor/servo-constellation-traits/icon.rs"]
mod icon;
#[path = "../vendor/servo-constellation/logins.rs"]
mod logins;
#[path = "../vendor/servo-constellation/page_answers.rs"]
mod page_answers;
#[path = "../vendor/servo-constellation/page_loads.rs"]
mod page_loads;
#[path = "../vendor/servo-constellation/page_log.rs"]
mod page_log;
#[path = "../vendor/servo-constellation/paint_messages.rs"]
mod paint_messages;
#[path = "../vendor/servo-constellation/permissions.rs"]
mod permissions;
#[path = "../vendor/servo-constellation/ports.rs"]
mod ports;
#[path = "../vendor/servo-constellation/posted_data.rs"]
mod posted_data;
#[path = "../vendor/servo-constellation/private_answers.rs"]
mod private_answers;
#[path = "../vendor/servo-constellation/process_manager.rs"]
mod process_manager;
#[path = "../vendor/servo-constellation/process_starts.rs"]
mod process_starts;
#[path = "../vendor/servo-constellation/questions.rs"]
mod questions;
#[path = "../vendor/servo-constellation/session_history.rs"]
mod session_history;
#[path = "../vendor/servo-constellation/site.rs"]
mod site;
#[path = "../vendor/servo-constellation/slot.rs"]
mod slot;
#[path = "../vendor/servo-constellation/sounds.rs"]
mod sounds;
#[path = "../vendor/servo-constellation/spelling.rs"]
mod spelling;
#[path = "../vendor/servo-constellation-traits/spelling.rs"]
mod wrong_words;

/// The original needs the rest of the crate. The history only passes it on.
mod browsingcontext {
    #[derive(Clone, Debug)]
    pub struct NewBrowsingContextInfo;
}

mod constellation {
    #[derive(Debug, Default)]
    pub struct BrowsingContextGroup;
}
