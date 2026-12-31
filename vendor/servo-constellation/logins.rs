/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The fields for logins that pages have, and the logins that the person sends with them. The window
//! offers to fill them in and to save them.
//!
//! A page only says that it has a field, and gives a channel that leads back to that field. Which
//! website it is comes from the constellation. So a login can't end up in a page that has taken the
//! place of the one that the person saw. The channel stays in here, because its other end can notice
//! when the last copy goes, and so how long somebody has kept one.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use log::warn;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::{Login, LoginPlaces, LoginToFill};

/// The vault doesn't save anything longer.
const LONGEST: usize = 4096;

/// A field for a login that has the focus, or had it last in its tab.
#[derive(Clone)]
pub struct Field {
    pub(crate) page: PipelineId,
    /// Such as `https://login.example.com`: the main page of the tab, all frames on the way down, and
    /// the page with the field. They are all of one website.
    pub origins: Vec<String>,
    /// The page says this, so it's only good for what the window shows.
    pub places: LoginPlaces,
}

/// A login that the person has sent to a website, or only its user name if the page didn't ask for
/// the password.
pub struct Sent {
    /// As in [`Field`].
    pub origins: Vec<String>,
    pub login: Login,
}

#[derive(Default)]
struct Tab {
    field: Option<(Field, GenericCallback<LoginToFill>)>,
    sent: Option<Sent>,
}

static TABS: Mutex<BTreeMap<WebViewId, Tab>> = Mutex::new(BTreeMap::new());

type Listener = Box<dyn Fn(WebViewId) + Send + Sync>;

static LISTENER: OnceLock<Listener> = OnceLock::new();

fn tabs() -> MutexGuard<'static, BTreeMap<WebViewId, Tab>> {
    TABS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Calls this each time something here has changed for a tab. Pages can cause that as often as they
/// like, so it must be quick. Call it once, before the first tab.
pub fn listen(listener: impl Fn(WebViewId) + Send + Sync + 'static) {
    let _ = LISTENER.set(Box::new(listener));
}

fn tell(tab: WebViewId) {
    if let Some(listener) = LISTENER.get() {
        listener(tab);
    }
}

/// The field to fill in, if the page with it is still there.
pub fn field_in(tab: WebViewId) -> Option<Field> {
    let tabs = tabs();
    let (field, _) = tabs.get(&tab)?.field.as_ref()?;
    Some(field.clone())
}

/// The last login that was sent in this tab, if nobody has taken it yet.
pub fn take_sent(tab: WebViewId) -> Option<Sent> {
    tabs().get_mut(&tab)?.sent.take()
}

/// Gives a login to the page with this field, and to no other. It goes to the field that had the focus
/// last there. False if that page is gone.
pub fn fill(tab: WebViewId, field: &Field, login: LoginToFill) -> bool {
    let tabs = tabs();
    let there = tabs.get(&tab).and_then(|tab| tab.field.as_ref());
    let Some((_, fill)) = there.filter(|(there, _)| there.page == field.page) else {
        return false;
    };
    let fill = fill.clone();
    drop(tabs);
    fill.send(login)
        .inspect_err(|error| warn!("A login didn't reach its page: {error:?}"))
        .is_ok()
}

pub(crate) fn can_be_sent(login: &Login) -> bool {
    let Login { username, password } = login;
    let is_empty = username.is_empty() && password.is_empty();
    !is_empty && username.len() <= LONGEST && password.len() <= LONGEST
}

pub(crate) fn show(tab: WebViewId, field: Field, fill: GenericCallback<LoginToFill>) {
    tabs().entry(tab).or_default().field = Some((field, fill));
    tell(tab);
}

pub(crate) fn sent(tab: WebViewId, sent: Sent) {
    tabs().entry(tab).or_default().sent = Some(sent);
    tell(tab);
}

/// The page isn't shown any more. What was sent in it can still be saved.
pub(crate) fn forget_page(page: PipelineId) {
    let mut left = vec![];
    for (id, tab) in tabs().iter_mut() {
        if tab.field.take_if(|(field, _)| field.page == page).is_some() {
            left.push(*id);
        }
    }
    left.into_iter().for_each(tell);
}

pub(crate) fn forget_tab(tab: WebViewId) {
    tabs().remove(&tab);
}
