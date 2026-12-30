/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! How the pages that the tabs show came here, for the address bar. This only says what the network
//! code saw itself, and nothing that a page process says.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use net::connector::is_post_quantum;
use net_traits::Metadata;
use servo_base::id::WebViewId;
use servo_url::ServoUrl;

/// How the page itself was encrypted on its way. Its images and scripts can come from elsewhere, and
/// the certificate can still have an older signature.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Connection {
    Encrypted,
    PostQuantum,
}

/// The address that answered, and how.
pub(crate) type Answered = (ServoUrl, Connection);

static SHOWN: Mutex<BTreeMap<WebViewId, Answered>> = Mutex::new(BTreeMap::new());

fn shown() -> MutexGuard<'static, BTreeMap<WebViewId, Answered>> {
    SHOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How the page that this tab shows came here, and from which address. The page can have changed its
/// address since then, but only within the origin. There's nothing for pages without encryption or
/// without a server. Ask again whenever the window hears of a change in the history: this can already
/// be about a newer page than the change, and then another one follows.
pub fn of(tab: WebViewId) -> Option<(ServoUrl, Connection)> {
    shown().get(&tab).cloned()
}

pub(crate) fn show(tab: WebViewId, answered: Option<Answered>) {
    match answered {
        Some(answered) => shown().insert(tab, answered),
        None => shown().remove(&tab),
    };
}

pub(crate) fn from_answer(answer: &Metadata) -> Option<Answered> {
    let tls = answer.tls_security_info.as_ref()?;
    if answer.final_url.scheme() != "https" {
        return None;
    }
    let connection = if is_post_quantum(tls) {
        Connection::PostQuantum
    } else {
        Connection::Encrypted
    };
    Some((answer.final_url.clone(), connection))
}
