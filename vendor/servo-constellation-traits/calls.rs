/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What goes between a page's process and the sockets for its calls, which the browser process owns.

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericSender;

/// What a page's process sends.
#[derive(Debug, Deserialize, Serialize)]
pub enum ToNetwork {
    Send {
        to: SocketAddr,
        data: Vec<u8>,
    },
    /// Looks for the addresses of a server.
    Find {
        host: String,
        port: u16,
    },
    /// That many pieces of data have arrived.
    Taken(usize),
}

/// What a page's process gets.
#[derive(Debug, Deserialize, Serialize)]
pub enum FromNetwork {
    /// Always the first one. The addresses are those of this side.
    Open {
        sender: GenericSender<ToNetwork>,
        addresses: Vec<SocketAddr>,
    },
    Found {
        host: String,
        port: u16,
        addresses: Vec<SocketAddr>,
    },
    Data {
        from: SocketAddr,
        data: Vec<u8>,
    },
    /// The page sends this to itself.
    Wake,
    Closed,
}
