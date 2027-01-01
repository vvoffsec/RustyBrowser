/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What a page process may ask of the window around the page, such as showing a question or using
//! the clipboard.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use embedder_traits::{
    AllowOrDeny, ClipboardAction, ContextMenuAction, EmbedderControlId, EmbedderControlRequest,
    EmbedderMsg, GeolocationError, InputEvent, InputEventAndId, InputEventId, MouseButton,
    MouseButtonAction, SimpleDialogRequest, TouchEventType, WebViewPoint,
};
use keyboard_types::{Key, KeyState, Modifiers, NamedKey, ShortcutMatcher};
use servo_base::id::{PipelineId, ScriptEventLoopId, WebViewId};
use servo_config::pref;
use webrender_api::units::DevicePoint;

use crate::questions::{self, Print};

type Refused = &'static str;

const OTHER_TAB: Refused = "it's about a tab without a page of the process";
const NOT_SHOWN: Refused = "the page isn't shown";
const NOT_MAIN_PAGE: Refused = "only the main page of the tab may send it";
const OTHER_PAGE: Refused = "it's about a page in another process";
const NOT_ASKED: Refused = "the person didn't press the keys for it";

/// In bytes. The window reads the address of the link under the mouse each time that it draws.
const LONGEST_LINK: usize = 10_000;

/// How long a page may use the clipboard after the person pressed the keys for it.
const CLIPBOARD_TIME: Duration = Duration::from_secs(5);

/// What the constellation knows about the pages of one process.
pub(crate) trait Pages {
    /// The tab that a page of the process is in. None for pages of other processes.
    fn tab_of(&self, page: PipelineId) -> Option<WebViewId>;
    /// Also counts pages that were left, or are still loading.
    fn has_page_in(&self, tab: WebViewId) -> bool;
    /// Whether the tab shows a page of the process now, also in a frame.
    fn shows_page_in(&self, tab: WebViewId) -> bool;
    /// The page of the process that fills the tab, instead of being in a frame.
    fn main_page(&self, tab: WebViewId) -> Option<MainPage>;
    /// The main page around a page of the process, or that page itself. None if it was left, and for
    /// frames that still load.
    fn main_page_of(&self, page: PipelineId) -> Option<MainPage>;
}

pub(crate) enum MainPage {
    Shown(PipelineId),
    /// The tab still shows the page before it.
    Loading(PipelineId),
}

#[derive(Debug, PartialEq)]
pub(crate) enum Decision {
    Pass,
    /// Pass it on once this page is shown. Before that, it would look like a message of the page
    /// that the person still sees.
    WaitFor(PipelineId),
}

/// What the person did, and which process was told about it.
#[derive(Default)]
pub(crate) struct PersonInput {
    /// The events that the process hasn't answered yet.
    events: HashMap<InputEventId, (ScriptEventLoopId, WebViewId)>,
    /// When the person last chose something, if no page was opened because of it yet.
    choices: HashMap<ScriptEventLoopId, Instant>,
    /// When the person last pressed the keys for copying or cutting.
    copies: HashMap<ScriptEventLoopId, Instant>,
    /// Each time that the person pressed the keys for pasting, until the page has pasted.
    pastes: Vec<(ScriptEventLoopId, Instant)>,
    /// When the person last pressed a key or button, if nothing was opened because of it yet, and
    /// where in the tab that was.
    presses: HashMap<ScriptEventLoopId, (Instant, Option<DevicePoint>)>,
    /// The same, for the button that opens the menu of what is under the mouse.
    menu_presses: HashMap<ScriptEventLoopId, (Instant, Option<DevicePoint>)>,
    /// Where the last menu that may be shown belongs, until the window hears of it.
    menu_place: Option<DevicePoint>,
    /// Processes where the person pressed something since they last showed a dialog.
    may_ask: HashSet<ScriptEventLoopId>,
    /// Processes where the person pressed something since they last left a page of it.
    used: HashSet<ScriptEventLoopId>,
    /// The main pages that have already shown a dialog.
    asked: HashMap<PipelineId, ScriptEventLoopId>,
}

impl PersonInput {
    pub(crate) fn sent(
        &mut self,
        to: ScriptEventLoopId,
        tab: WebViewId,
        event: &InputEventAndId,
        now: Instant,
    ) {
        self.events.insert(event.id, (to, tab));
        if is_choice(&event.event) {
            self.chose(to, now);
        }
        if is_press(&event.event) {
            self.presses.insert(to, (now, place_of(&event.event)));
            self.may_ask.insert(to);
        }
        // Here, keys such as Shift and text from an input method count too: the page asks for the
        // person's words with the first one.
        let is_key = matches!(&event.event, InputEvent::Keyboard(event)
            if event.event.state == KeyState::Down
                && event.event.key != Key::Named(NamedKey::Escape));
        let is_text = matches!(&event.event, InputEvent::Ime(_));
        if is_key || is_text || is_press(&event.event) || opens_menu(&event.event) {
            self.used.insert(to);
        }
        if opens_menu(&event.event) {
            self.menu_presses.insert(to, (now, place_of(&event.event)));
        }
        match clipboard_action(&event.event) {
            Some(ClipboardAction::Copy | ClipboardAction::Cut) => {
                self.copies.insert(to, now);
            }
            Some(ClipboardAction::Paste) => {
                self.pastes.retain(|(_, pressed)| is_recent(*pressed, now));
                self.pastes.push((to, now));
            }
            None => {}
        }
    }

    /// Forgets the processes that have ended.
    pub(crate) fn keep_only(&mut self, running: &HashSet<ScriptEventLoopId>) {
        self.events
            .retain(|_, (process, _)| running.contains(process));
        self.choices.retain(|process, _| running.contains(process));
        self.copies.retain(|process, _| running.contains(process));
        self.pastes.retain(|(process, _)| running.contains(process));
        self.presses.retain(|process, _| running.contains(process));
        self.menu_presses
            .retain(|process, _| running.contains(process));
        self.may_ask.retain(|process| running.contains(process));
        self.used.retain(|process| running.contains(process));
        self.asked.retain(|_, process| running.contains(process));
    }

    fn chose(&mut self, process: ScriptEventLoopId, now: Instant) {
        self.choices.insert(process, now);
    }

    /// Whether the person has just chosen something in one of the pages of a process. This is what
    /// <https://html.spec.whatwg.org/multipage/#transient-activation> is for, but stricter, also for
    /// the header `Sec-Fetch-User`.
    pub(crate) fn has_chosen(&self, process: ScriptEventLoopId, now: Instant) -> bool {
        self.choices
            .get(&process)
            .is_some_and(|chosen| is_active(*chosen, now))
    }

    /// Each choice is good for opening one page. Otherwise a page could try many websites after one
    /// click, and see at which ones the person is asked to unlock their sign-ins.
    pub(crate) fn take_choice(&mut self, process: ScriptEventLoopId, now: Instant) -> bool {
        let has_chosen = self.has_chosen(process, now);
        self.choices.remove(&process);
        has_chosen
    }

    /// The person left a page of this process, and means the next one from now on.
    pub(crate) fn left(&mut self, process: ScriptEventLoopId) {
        self.presses.remove(&process);
        self.menu_presses.remove(&process);
        self.may_ask.remove(&process);
        self.used.remove(&process);
    }

    /// However long ago that was, and whatever was opened because of it.
    pub(crate) fn is_used(&self, process: ScriptEventLoopId) -> bool {
        self.used.contains(&process)
    }

    /// Each press is good for opening one thing over the page or beside it: a list, a window for
    /// files, the whole screen or another tab.
    pub(crate) fn take_press(&mut self, process: ScriptEventLoopId, now: Instant) -> bool {
        self.take_press_and_place(process, now).is_some()
    }

    /// The same. Returns where it was, or nothing in there if it was a key.
    pub(crate) fn take_press_and_place(
        &mut self,
        process: ScriptEventLoopId,
        now: Instant,
    ) -> Option<Option<DevicePoint>> {
        let (pressed, place) = self.presses.remove(&process)?;
        is_active(pressed, now).then_some(place)
    }

    fn take_menu_press(&mut self, process: ScriptEventLoopId, now: Instant) -> bool {
        let press = self.menu_presses.remove(&process);
        let press = press.filter(|(pressed, _)| is_active(*pressed, now));
        self.menu_place = press.and_then(|(_, place)| place);
        press.is_some()
    }

    pub(crate) fn take_menu_place(&mut self) -> Option<DevicePoint> {
        self.menu_place.take()
    }

    /// A page can show one dialog by itself, one more after the person did something in it, however
    /// long ago, and one more after each answer. The window decides whether an answer counts.
    fn take_question(
        &mut self,
        process: ScriptEventLoopId,
        tab: WebViewId,
        page: PipelineId,
    ) -> bool {
        let is_first = self.asked.insert(page, process).is_none();
        is_first || questions::take_answer(tab) || self.may_ask.remove(&process)
    }

    pub(crate) fn judge_print(
        &mut self,
        process: ScriptEventLoopId,
        tab: WebViewId,
        page: PipelineId,
        now: Instant,
    ) -> Print {
        if self.take_press(process, now) {
            Print::Now
        } else if self.take_question(process, tab, page) {
            Print::Ask
        } else {
            Print::No
        }
    }

    /// The person picked this in the menu that the browser shows for a page. It's as good as the
    /// keys for it.
    pub(crate) fn picked(
        &mut self,
        process: ScriptEventLoopId,
        action: ContextMenuAction,
        now: Instant,
    ) {
        match action {
            ContextMenuAction::Copy
            | ContextMenuAction::Cut
            | ContextMenuAction::CopyLink
            | ContextMenuAction::CopyImageLink => {
                self.copies.insert(process, now);
            }
            ContextMenuAction::Paste => self.pastes.push((process, now)),
            _ => {}
        }
    }

    fn may_copy(&self, process: ScriptEventLoopId, now: Instant) -> bool {
        self.copies
            .get(&process)
            .is_some_and(|pressed| is_recent(*pressed, now))
    }

    /// Pressing the keys once is good for reading the clipboard once.
    fn take_paste(&mut self, process: ScriptEventLoopId, now: Instant) -> bool {
        let press = self
            .pastes
            .iter()
            .position(|(to, pressed)| *to == process && is_recent(*pressed, now));
        press.map(|press| self.pastes.remove(press)).is_some()
    }
}

fn is_recent(pressed: Instant, now: Instant) -> bool {
    now.saturating_duration_since(pressed) < CLIPBOARD_TIME
}

fn is_active(pressed: Instant, now: Instant) -> bool {
    let time = pref!(dom_transient_activation_duration_ms).max(0) as u64;
    now.saturating_duration_since(pressed) < Duration::from_millis(time)
}

/// Whether this is something that a person does once, and that a page may answer.
/// <https://html.spec.whatwg.org/multipage/#activation-triggering-input-event>
fn is_press(event: &InputEvent) -> bool {
    match event {
        InputEvent::Keyboard(event) => {
            event.event.state == KeyState::Down
                && event.event.key != Key::Named(NamedKey::Escape)
                && !is_modifier(&event.event.key)
                && !event.event.repeat
        }
        _ => is_choice(event),
    }
}

fn place_of(event: &InputEvent) -> Option<DevicePoint> {
    let point = match event {
        InputEvent::MouseButton(event) => event.point,
        InputEvent::Touch(event) => event.point,
        _ => return None,
    };
    match point {
        WebViewPoint::Device(point) => Some(point),
        // The window never sends these.
        WebViewPoint::Page(_) => None,
    }
}

/// These come before the browser's own shortcuts, and do nothing by themselves.
#[expect(deprecated)]
fn is_modifier(key: &Key) -> bool {
    use NamedKey::*;
    matches!(
        key,
        Key::Named(
            Alt | AltGraph
                | CapsLock
                | Control
                | Fn
                | FnLock
                | Hyper
                | Meta
                | NumLock
                | ScrollLock
                | Shift
                | Super
                | Symbol
                | SymbolLock
        )
    )
}

/// Servo's pages show the menu for what is under the mouse when the second button goes down.
fn opens_menu(event: &InputEvent) -> bool {
    matches!(event, InputEvent::MouseButton(event)
        if event.action == MouseButtonAction::Down && event.button == MouseButton::Secondary)
}

/// Whether the person may want to open something with this. Pages count all keys but Escape:
/// <https://html.spec.whatwg.org/multipage/#activation-triggering-input-event>. But whoever writes a
/// text doesn't choose anything with each letter or space. Control and S do, because an editor may
/// save a file then.
fn is_choice(event: &InputEvent) -> bool {
    match event {
        InputEvent::Keyboard(event) => {
            let event = &event.event;
            let is_key = event.key == Key::Named(NamedKey::Enter)
                || event.modifiers == COMMAND
                    && matches!(&event.key, Key::Character(key) if key.eq_ignore_ascii_case("s"));
            event.state == KeyState::Down && is_key && !event.repeat
        }
        InputEvent::MouseButton(event) => matches!(event.action, MouseButtonAction::Down),
        InputEvent::Touch(event) => matches!(event.event_type, TouchEventType::Up),
        _ => false,
    }
}

/// The key that makes a shortcut out of a letter.
const COMMAND: Modifiers = if cfg!(target_os = "macos") {
    Modifiers::META
} else {
    Modifiers::CONTROL
};

/// These are the keys that Servo's pages use the clipboard for.
fn clipboard_action(event: &InputEvent) -> Option<ClipboardAction> {
    let event = match event {
        InputEvent::EditingAction(action) => return Some(*action),
        InputEvent::Keyboard(event) => &event.event,
        _ => return None,
    };
    ShortcutMatcher::new(event.state, event.key.clone(), event.modifiers)
        .shortcut(COMMAND, 'C', || Some(ClipboardAction::Copy))
        .shortcut(COMMAND, 'X', || Some(ClipboardAction::Cut))
        .shortcut(COMMAND, 'V', || Some(ClipboardAction::Paste))
        .shortcut(COMMAND | Modifiers::SHIFT, 'V', || {
            Some(ClipboardAction::Paste)
        })
        .otherwise(|| None)
        .flatten()
}

/// Checks a message of the process `from`.
pub(crate) fn check(
    from: ScriptEventLoopId,
    message: &mut EmbedderMsg,
    pages: &impl Pages,
    input: &mut PersonInput,
    now: Instant,
) -> Result<Decision, Refused> {
    let shows_page_in = |tab| pages.shows_page_in(tab).then_some(()).ok_or(NOT_SHOWN);
    let main_page = |tab| match pages.main_page(tab) {
        Some(MainPage::Shown(_)) => Ok(Decision::Pass),
        Some(MainPage::Loading(page)) => Ok(Decision::WaitFor(page)),
        None => Err(NOT_MAIN_PAGE),
    };

    let main_page_of = |id: &EmbedderControlId| pages.main_page_of(id.pipeline_id).ok_or(NOT_SHOWN);

    match message {
        EmbedderMsg::Status(tab, link) => {
            shows_page_in(*tab)?;
            link.take_if(|link| link.len() > LONGEST_LINK);
        }
        EmbedderMsg::SetCursor(tab, _) | EmbedderMsg::NotifyFullscreenStateChanged(tab, false) => {
            shows_page_in(*tab)?
        }
        EmbedderMsg::NotifyFullscreenStateChanged(tab, true) => {
            shows_page_in(*tab)?;
            if !input.take_press(from, now) {
                return Err(NOT_ASKED);
            }
        }
        EmbedderMsg::ShowConsoleApiMessage(Some(tab), ..) => {
            pages.has_page_in(*tab).then_some(()).ok_or(OTHER_TAB)?
        }
        // Some kinds of workers don't know their tab.
        EmbedderMsg::ShowConsoleApiMessage(None, ..) => {}

        EmbedderMsg::NotifyLoadStatusChanged(tab, _) => {
            return main_page(*tab);
        }

        EmbedderMsg::GetClipboardText(tab, _) => {
            shows_page_in(*tab)?;
            if !input.take_paste(from, now) {
                return Err(NOT_ASKED);
            }
        }
        EmbedderMsg::SetClipboardText(tab, _) | EmbedderMsg::ClearClipboard(tab) => {
            shows_page_in(*tab)?;
            if !input.may_copy(from, now) {
                return Err(NOT_ASKED);
            }
        }

        EmbedderMsg::HideEmbedderControl(id) => is_own_control(id, pages)?,

        // These look like a part of the page. The page doesn't wait for them, and hears what the
        // person picked only once they have, so it can't tell from the time what other sites do.
        EmbedderMsg::ShowEmbedderControl(id, place, control) => {
            is_own_control(id, pages)?;
            if place.pipeline_id != id.pipeline_id {
                return Err(OTHER_PAGE);
            }
            if let MainPage::Loading(page) = main_page_of(id)? {
                return Ok(Decision::WaitFor(page));
            }
            let is_wanted = match control {
                EmbedderControlRequest::SelectElement(_)
                | EmbedderControlRequest::ColorPicker(_) => input.take_press(from, now),
                EmbedderControlRequest::ContextMenu(_) => input.take_menu_press(from, now),
                // Nobody answers these.
                EmbedderControlRequest::InputMethod(_) | EmbedderControlRequest::Tooltip(_) => true,
                EmbedderControlRequest::FilePicker(_) => return Err("files have another way"),
            };
            if !is_wanted {
                return Err(NOT_ASKED);
            }
        }

        // Only the process of the main page may ask, because the person takes it for a question from
        // the site in the address bar. The page waits, but for a person, and never in a loop.
        EmbedderMsg::ShowSimpleDialog(tab, dialog) => {
            let (SimpleDialogRequest::Alert { id, .. }
            | SimpleDialogRequest::Confirm { id, .. }
            | SimpleDialogRequest::Prompt { id, .. }) = dialog;
            is_own_control(id, pages)?;
            if id.webview_id != *tab {
                return Err(OTHER_TAB);
            }
            match main_page_of(id)? {
                MainPage::Loading(page) => return Ok(Decision::WaitFor(page)),
                MainPage::Shown(page) => {
                    if !matches!(pages.main_page(*tab), Some(MainPage::Shown(_))) {
                        return Err(NOT_MAIN_PAGE);
                    }
                    if !input.take_question(from, *tab, page) {
                        return Err(NOT_ASKED);
                    }
                }
            }
        }

        // The page that the mouse left also answers, but it's not the one that counts.
        EmbedderMsg::InputEventsHandled(tab, outcomes) => outcomes.retain(|outcome| {
            let is_its_own = input.events.get(&outcome.id) == Some(&(from, *tab));
            if is_its_own {
                input.events.remove(&outcome.id);
            }
            is_its_own
        }),

        // Pages also send it to the constellation, which knows whether they are shown.
        EmbedderMsg::ChangePageTitle(..) => return Err("the title comes from the constellation"),
        EmbedderMsg::SetFavicon(..) => return Err("the icon comes from the constellation"),

        // The time until the window's thread answers would tell what other sites do. Permissions go
        // through `permissions.rs`.
        EmbedderMsg::GetWindowRect(..)
        | EmbedderMsg::GetScreenMetrics(..)
        | EmbedderMsg::AllowUnload(..)
        | EmbedderMsg::PromptPermission(..)
        | EmbedderMsg::RequestPermission(..) => return Err("pages may not wait for the window"),

        // Either only the browser itself sends these, or they're for something that is turned off:
        // windows that a page opened, protocol handlers, Bluetooth, screen readers and gamepads.
        // Notifications and the location go through `permissions.rs`.
        _ => return Err("pages have no use for it in this browser"),
    }
    Ok(Decision::Pass)
}

fn is_own_control(id: &EmbedderControlId, pages: &impl Pages) -> Result<(), Refused> {
    let is_own = pages.tab_of(id.pipeline_id) == Some(id.webview_id);
    is_own.then_some(()).ok_or(OTHER_PAGE)
}

/// Whether a page of the process `from` may let the person pick files now. If the person has just
/// dropped some on it, it gets those instead. Otherwise the list is empty.
pub(crate) fn may_pick_files(
    from: ScriptEventLoopId,
    id: &EmbedderControlId,
    pages: &impl Pages,
    input: &mut PersonInput,
    now: Instant,
) -> Result<Vec<PathBuf>, Refused> {
    is_own_control(id, pages)?;
    if !matches!(pages.main_page_of(id.pipeline_id), Some(MainPage::Shown(_))) {
        return Err(NOT_SHOWN);
    }
    if let Some(files) = questions::take_files(id.pipeline_id) {
        return Ok(files);
    }
    let is_wanted = input.take_press(from, now);
    is_wanted.then(Vec::new).ok_or(NOT_ASKED)
}

/// Answers a message that was refused, because the page can be waiting for it.
pub(crate) fn refuse(message: EmbedderMsg) {
    match message {
        EmbedderMsg::GetClipboardText(_, answer) => {
            let _ = answer.send(Err("The clipboard wasn't asked for".to_owned()));
        }
        EmbedderMsg::AllowUnload(_, answer) => {
            let _ = answer.send(AllowOrDeny::Allow);
        }
        EmbedderMsg::PromptPermission(_, _, answer) => {
            let _ = answer.send(AllowOrDeny::Deny);
        }
        EmbedderMsg::RequestPermission(_, _, answer) => {
            let _ = answer.send(AllowOrDeny::Deny);
        }
        EmbedderMsg::RequestGeolocationPosition(_, _, answer)
        | EmbedderMsg::StartGeolocationWatch(_, _, answer) => {
            let _ = answer.send(Err(GeolocationError::permission_denied("Not allowed")));
        }
        // The page notices that the others go away.
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use embedder_traits::{
        AlertResponse, ContextMenuRequest, Cursor, InputEventOutcome, KeyboardEvent, LoadStatus,
        MouseButtonEvent, PermissionFeature, PipelineRect, RgbColor, TooltipRequest, TouchEvent,
        TouchId, TouchPointerType,
    };
    use euclid::Rect;
    use keyboard_types::{Code, Location};
    use servo_base::Epoch;
    use servo_base::generic_channel::{self, GenericCallback, GenericReceiver};
    use servo_base::id::{
        BrowsingContextId, Index, PipelineNamespaceId, TEST_NAMESPACE, TEST_PIPELINE_ID,
        TEST_WEBVIEW_ID,
    };

    use super::*;

    /// A process with one page, in the tab [`TEST_WEBVIEW_ID`].
    struct OnePage {
        main_page: Option<fn() -> MainPage>,
        is_left: bool,
    }

    const MAIN: OnePage = OnePage {
        main_page: Some(|| MainPage::Shown(TEST_PIPELINE_ID)),
        is_left: false,
    };
    const LOADING: OnePage = OnePage {
        main_page: Some(|| MainPage::Loading(TEST_PIPELINE_ID)),
        is_left: false,
    };
    const FRAME: OnePage = OnePage {
        main_page: None,
        is_left: false,
    };
    /// The page is only in the history. The tab shows another one of the same process.
    const LEFT: OnePage = OnePage {
        main_page: Some(|| MainPage::Shown(other_page())),
        is_left: true,
    };

    impl Pages for OnePage {
        fn tab_of(&self, page: PipelineId) -> Option<WebViewId> {
            (page == TEST_PIPELINE_ID).then_some(TEST_WEBVIEW_ID)
        }

        fn has_page_in(&self, tab: WebViewId) -> bool {
            tab == TEST_WEBVIEW_ID
        }

        fn shows_page_in(&self, tab: WebViewId) -> bool {
            tab == TEST_WEBVIEW_ID && !self.is_left
        }

        fn main_page_of(&self, page: PipelineId) -> Option<MainPage> {
            let is_there = self.tab_of(page).is_some() && !self.is_left;
            // The page of another process is around a frame.
            is_there.then(|| {
                let main_page = self.main_page.map(|page| page());
                main_page.unwrap_or(MainPage::Shown(other_page()))
            })
        }

        fn main_page(&self, tab: WebViewId) -> Option<MainPage> {
            self.main_page
                .filter(|_| self.has_page_in(tab))
                .map(|page| page())
        }
    }

    fn other_tab() -> WebViewId {
        WebViewId::mock_for_testing(BrowsingContextId {
            namespace_id: PipelineNamespaceId(TEST_NAMESPACE.0 + 1),
            index: Index::new(1).unwrap(),
        })
    }

    fn other_page() -> PipelineId {
        PipelineId {
            namespace_id: PipelineNamespaceId(TEST_NAMESPACE.0 + 1),
            index: Index::new(1).unwrap(),
        }
    }

    fn decide(pages: &OnePage, mut message: EmbedderMsg) -> Result<Decision, Refused> {
        check(
            ScriptEventLoopId::new(),
            &mut message,
            pages,
            &mut PersonInput::default(),
            Instant::now(),
        )
    }

    fn alert(tab: WebViewId, page: PipelineId) -> EmbedderMsg {
        let (response_sender, _) = generic_channel::channel::<AlertResponse>().unwrap();
        let id = control(tab, page);
        let message = "Hello".to_owned();
        let dialog = SimpleDialogRequest::Alert {
            id,
            message,
            response_sender,
        };
        EmbedderMsg::ShowSimpleDialog(tab, dialog)
    }

    fn control(webview_id: WebViewId, pipeline_id: PipelineId) -> EmbedderControlId {
        EmbedderControlId {
            webview_id,
            pipeline_id,
            index: Epoch(0),
        }
    }

    fn press(key: &str, modifiers: Modifiers) -> InputEventAndId {
        InputEvent::Keyboard(KeyboardEvent::new_without_event(
            KeyState::Down,
            Key::Character(key.to_owned()),
            Code::Unidentified,
            Location::Standard,
            modifiers,
            false,
            false,
        ))
        .into()
    }

    fn named(key: NamedKey) -> InputEventAndId {
        let mut event = press("a", Modifiers::empty());
        if let InputEvent::Keyboard(event) = &mut event.event {
            event.event.key = Key::Named(key);
        }
        event
    }

    type Text = Result<String, String>;

    fn read_clipboard(tab: WebViewId) -> (EmbedderMsg, GenericReceiver<Text>) {
        let (answer, text) = GenericCallback::new_blocking().unwrap();
        (EmbedderMsg::GetClipboardText(tab, answer), text)
    }

    #[test]
    fn the_window_gets_no_endless_link() {
        for (length, is_shown) in [(LONGEST_LINK, true), (LONGEST_LINK + 1, false)] {
            let link = Some("a".repeat(length));
            let mut message = EmbedderMsg::Status(TEST_WEBVIEW_ID, link);
            let input = &mut PersonInput::default();
            check(
                ScriptEventLoopId::new(),
                &mut message,
                &MAIN,
                input,
                Instant::now(),
            )
            .unwrap();
            assert!(matches!(message, EmbedderMsg::Status(_, link) if link.is_some() == is_shown));
        }
    }

    #[test]
    fn a_process_only_speaks_for_its_own_tabs() {
        let messages: [fn(WebViewId) -> EmbedderMsg; 2] = [
            |tab| EmbedderMsg::Status(tab, None),
            |tab| EmbedderMsg::SetCursor(tab, Cursor::Default),
        ];
        for message in messages {
            assert_eq!(decide(&FRAME, message(TEST_WEBVIEW_ID)), Ok(Decision::Pass));
            assert_eq!(decide(&FRAME, message(other_tab())), Err(NOT_SHOWN));
            assert_eq!(decide(&MAIN, message(other_tab())), Err(NOT_SHOWN));
        }
    }

    #[test]
    fn no_page_waits_for_the_window() {
        let tab = TEST_WEBVIEW_ID;
        let messages = [
            EmbedderMsg::GetWindowRect(tab, generic_channel::channel().unwrap().0),
            EmbedderMsg::GetScreenMetrics(tab, generic_channel::channel().unwrap().0),
            EmbedderMsg::AllowUnload(tab, generic_channel::channel().unwrap().0),
            EmbedderMsg::PromptPermission(
                tab,
                PermissionFeature::Camera,
                generic_channel::channel().unwrap().0,
            ),
        ];
        for message in messages {
            assert!(decide(&MAIN, message).is_err());
        }
    }

    #[test]
    fn only_the_main_page_speaks_for_the_tab() {
        let message = |tab| EmbedderMsg::NotifyLoadStatusChanged(tab, LoadStatus::Complete);
        assert_eq!(decide(&MAIN, message(TEST_WEBVIEW_ID)), Ok(Decision::Pass));
        assert!(decide(&FRAME, message(TEST_WEBVIEW_ID)).is_err());
        assert!(decide(&MAIN, message(other_tab())).is_err());
        // The tab still shows another page.
        assert_eq!(
            decide(&LOADING, message(TEST_WEBVIEW_ID)),
            Ok(Decision::WaitFor(TEST_PIPELINE_ID))
        );
    }

    #[test]
    fn controls_belong_to_a_page_of_the_process() {
        let hide = |page| {
            let id = control(TEST_WEBVIEW_ID, page);
            decide(&FRAME, EmbedderMsg::HideEmbedderControl(id))
        };
        assert_eq!(hide(TEST_PIPELINE_ID), Ok(Decision::Pass));
        assert!(hide(other_page()).is_err());
    }

    fn show(page: PipelineId, control: EmbedderControlRequest) -> EmbedderMsg {
        let place = PipelineRect {
            rect: Rect::zero(),
            pipeline_id: page,
        };
        EmbedderMsg::ShowEmbedderControl(self::control(TEST_WEBVIEW_ID, page), place, control)
    }

    fn color() -> EmbedderControlRequest {
        let (red, green, blue) = (0, 0, 0);
        EmbedderControlRequest::ColorPicker(RgbColor { red, green, blue })
    }

    fn menu() -> EmbedderControlRequest {
        EmbedderControlRequest::ContextMenu(ContextMenuRequest {
            element_info: Default::default(),
            items: vec![],
        })
    }

    fn mouse_down(button: MouseButton) -> InputEventAndId {
        let point = WebViewPoint::Page(Default::default());
        InputEvent::MouseButton(MouseButtonEvent::new(
            MouseButtonAction::Down,
            button,
            point,
        ))
        .into()
    }

    #[test]
    fn each_press_opens_one_thing() {
        let process = ScriptEventLoopId::new();
        let start = Instant::now();
        let mut input = PersonInput::default();
        let try_to = |input: &mut PersonInput, mut message, now| {
            check(process, &mut message, &FRAME, input, now).is_ok()
        };
        let tab = TEST_WEBVIEW_ID;
        let full = || EmbedderMsg::NotifyFullscreenStateChanged(tab, true);
        let list = || show(TEST_PIPELINE_ID, color());
        let right_menu = || show(TEST_PIPELINE_ID, menu());

        for message in [full(), list(), right_menu()] {
            assert!(!try_to(&mut input, message, start));
        }
        // Nobody has to do anything for these.
        let text = "text".to_owned();
        let tooltip = EmbedderControlRequest::Tooltip(TooltipRequest { text });
        assert!(try_to(&mut input, show(TEST_PIPELINE_ID, tooltip), start));
        let leave = EmbedderMsg::NotifyFullscreenStateChanged(tab, false);
        assert!(try_to(&mut input, leave, start));

        let mut press_and_try = |event: InputEventAndId, message, now| {
            input = PersonInput::default();
            input.sent(process, tab, &event, start);
            assert!(!try_to(&mut input, show(other_page(), color()), now));
            let first = try_to(&mut input, message, now);
            assert!(!try_to(&mut input, full(), now) || !first);
            first
        };
        let click = || mouse_down(MouseButton::Primary);
        assert!(press_and_try(click(), list(), start));
        assert!(press_and_try(press(" ", Modifiers::empty()), full(), start));
        assert!(!press_and_try(named(NamedKey::Control), full(), start));
        assert!(!press_and_try(named(NamedKey::Escape), full(), start));
        assert!(!press_and_try(click(), right_menu(), start));
        let time = Duration::from_millis(pref!(dom_transient_activation_duration_ms) as u64);
        assert!(!press_and_try(click(), list(), start + time));

        let mut input = PersonInput::default();
        input.sent(process, tab, &mouse_down(MouseButton::Secondary), start);
        assert!(try_to(&mut input, right_menu(), start));
        assert!(!try_to(&mut input, right_menu(), start));
    }

    #[test]
    fn a_page_that_was_left_asks_for_nothing() {
        let process = ScriptEventLoopId::new();
        let now = Instant::now();
        let tab = TEST_WEBVIEW_ID;
        let text = "text".to_owned();
        let tooltip = || EmbedderControlRequest::Tooltip(TooltipRequest { text: text.clone() });
        let messages: [&dyn Fn() -> EmbedderMsg; 6] = [
            &|| alert(tab, TEST_PIPELINE_ID),
            &|| show(TEST_PIPELINE_ID, color()),
            &|| show(TEST_PIPELINE_ID, tooltip()),
            &|| EmbedderMsg::NotifyFullscreenStateChanged(tab, true),
            &|| EmbedderMsg::NotifyFullscreenStateChanged(tab, false),
            &|| EmbedderMsg::Status(tab, None),
        ];
        let pressed = || {
            let mut input = PersonInput::default();
            input.sent(process, tab, &mouse_down(MouseButton::Primary), now);
            input
        };
        for message in messages {
            let decide =
                |pages, input: &mut PersonInput| check(process, &mut message(), pages, input, now);
            assert_eq!(decide(&MAIN, &mut pressed()), Ok(Decision::Pass));
            assert!(decide(&LEFT, &mut pressed()).is_err());
        }
        let id = control(tab, TEST_PIPELINE_ID);
        assert!(may_pick_files(process, &id, &MAIN, &mut pressed(), now).is_ok());
        assert!(may_pick_files(process, &id, &LEFT, &mut pressed(), now).is_err());

        // What was pressed in it doesn't count for the next page.
        let mut input = pressed();
        input.left(process);
        assert!(may_pick_files(process, &id, &MAIN, &mut input, now).is_err());
    }

    #[test]
    fn files_are_picked_after_a_press() {
        let process = ScriptEventLoopId::new();
        let now = Instant::now();
        let mut input = PersonInput::default();
        let may_pick = |input: &mut PersonInput, page| {
            may_pick_files(process, &control(TEST_WEBVIEW_ID, page), &FRAME, input, now).is_ok()
        };
        assert!(!may_pick(&mut input, TEST_PIPELINE_ID));
        input.sent(
            process,
            TEST_WEBVIEW_ID,
            &mouse_down(MouseButton::Primary),
            now,
        );
        assert!(!may_pick(&mut input, other_page()));
        assert!(may_pick(&mut input, TEST_PIPELINE_ID));
        assert!(!may_pick(&mut input, TEST_PIPELINE_ID));
    }

    #[test]
    fn only_the_main_page_asks_and_never_in_a_loop() {
        let tab = TEST_WEBVIEW_ID;
        let ask = || alert(tab, TEST_PIPELINE_ID);
        assert!(decide(&FRAME, ask()).is_err());
        assert!(decide(&MAIN, alert(tab, other_page())).is_err());
        assert!(decide(&MAIN, alert(other_tab(), TEST_PIPELINE_ID)).is_err());
        assert_eq!(
            decide(&LOADING, ask()),
            Ok(Decision::WaitFor(TEST_PIPELINE_ID))
        );

        let process = ScriptEventLoopId::new();
        let start = Instant::now();
        let mut input = PersonInput::default();
        let may_ask =
            |input: &mut PersonInput, now| check(process, &mut ask(), &MAIN, input, now).is_ok();
        assert!(may_ask(&mut input, start));
        assert!(!may_ask(&mut input, start));
        questions::answered(tab);
        assert!(may_ask(&mut input, start));
        assert!(!may_ask(&mut input, start));
        // A site can take long to answer before the page says that all went well.
        for _ in 0..3 {
            input.sent(process, tab, &mouse_down(MouseButton::Primary), start);
        }
        let later = start + Duration::from_secs(60);
        assert!(may_ask(&mut input, later));
        assert!(!may_ask(&mut input, later));
    }

    #[test]
    fn the_browsers_menu_is_as_good_as_the_keys() {
        let process = ScriptEventLoopId::new();
        let now = Instant::now();
        let mut input = PersonInput::default();
        input.picked(process, ContextMenuAction::SelectAll, now);
        assert!(!input.may_copy(process, now) && !input.take_paste(process, now));
        input.picked(process, ContextMenuAction::Paste, now);
        assert!(!input.may_copy(process, now) && input.take_paste(process, now));
        assert!(!input.take_paste(process, now));
        input.picked(process, ContextMenuAction::CopyLink, now);
        assert!(input.may_copy(process, now));
    }

    #[test]
    fn what_the_browser_doesnt_use_is_refused() {
        let (answer, _) = generic_channel::channel().unwrap();
        assert!(decide(&MAIN, EmbedderMsg::RequestDevtoolsConnection(answer)).is_err());
        let started = EmbedderMsg::OnDevtoolsStarted(Ok(1), String::new());
        assert!(decide(&MAIN, started).is_err());
        let title = EmbedderMsg::ChangePageTitle(TEST_WEBVIEW_ID, Some("Hello".to_owned()));
        assert!(decide(&MAIN, title).is_err());
        assert!(decide(&MAIN, EmbedderMsg::SetFavicon(TEST_WEBVIEW_ID, None)).is_err());
    }

    #[test]
    fn the_clipboard_is_read_once_each_time_the_person_pastes() {
        let (process, other) = (ScriptEventLoopId::new(), ScriptEventLoopId::new());
        let mut input = PersonInput::default();
        let start = Instant::now();
        let read = |input: &mut PersonInput, process, tab, now| {
            check(process, &mut read_clipboard(tab).0, &FRAME, input, now).is_ok()
        };
        assert!(!read(&mut input, process, TEST_WEBVIEW_ID, start));

        // Other keys don't count, and neither does letting go of the right ones.
        let mut release = press("v", COMMAND);
        if let InputEvent::Keyboard(event) = &mut release.event {
            event.event.state = KeyState::Up;
        }
        for event in [press("v", Modifiers::empty()), press("c", COMMAND), release] {
            input.sent(process, TEST_WEBVIEW_ID, &event, start);
        }
        assert!(!read(&mut input, process, TEST_WEBVIEW_ID, start));

        input.sent(process, TEST_WEBVIEW_ID, &press("v", COMMAND), start);
        input.sent(process, TEST_WEBVIEW_ID, &press("V", COMMAND), start);
        assert!(!read(&mut input, other, TEST_WEBVIEW_ID, start));
        assert!(!read(&mut input, process, other_tab(), start));
        assert!(read(&mut input, process, TEST_WEBVIEW_ID, start));
        assert!(read(&mut input, process, TEST_WEBVIEW_ID, start));
        assert!(!read(&mut input, process, TEST_WEBVIEW_ID, start));

        // The page can't keep it for later.
        input.sent(process, TEST_WEBVIEW_ID, &press("v", COMMAND), start);
        let later = start + CLIPBOARD_TIME;
        assert!(!read(&mut input, process, TEST_WEBVIEW_ID, later));
    }

    #[test]
    fn the_clipboard_is_only_written_when_the_person_copies() {
        let process = ScriptEventLoopId::new();
        let mut input = PersonInput::default();
        let start = Instant::now();
        let write = |input: &mut PersonInput, now| {
            let mut text = EmbedderMsg::SetClipboardText(TEST_WEBVIEW_ID, "text".to_owned());
            check(process, &mut text, &FRAME, input, now).is_ok()
        };
        input.sent(process, TEST_WEBVIEW_ID, &press("v", COMMAND), start);
        assert!(!write(&mut input, start));
        for key in ["c", "x"] {
            let mut input = PersonInput::default();
            input.sent(process, TEST_WEBVIEW_ID, &press(key, COMMAND), start);
            // A page can put several kinds of text there.
            assert!(write(&mut input, start) && write(&mut input, start));
            assert!(!write(&mut input, start + CLIPBOARD_TIME));
        }
    }

    #[test]
    fn only_real_input_is_a_choice_and_good_for_one_page() {
        let process = ScriptEventLoopId::new();
        let start = Instant::now();
        let chosen_by = |event: InputEventAndId, now| {
            let mut input = PersonInput::default();
            input.sent(process, TEST_WEBVIEW_ID, &event, start);
            assert!(!input.take_choice(ScriptEventLoopId::new(), now));
            let has_chosen = input.has_chosen(process, now);
            assert_eq!(input.take_choice(process, now), has_chosen);
            assert!(!input.take_choice(process, now));
            has_chosen
        };

        let point = WebViewPoint::Page(Default::default());
        let mouse = |action| {
            InputEvent::MouseButton(MouseButtonEvent::new(action, MouseButton::Primary, point))
                .into()
        };
        let touch = |kind| {
            let kind = TouchEvent::new(kind, TouchId(1), point, TouchPointerType::Touch);
            InputEvent::Touch(kind).into()
        };
        assert!(chosen_by(named(NamedKey::Enter), start));
        assert!(chosen_by(press("s", COMMAND), start));
        assert!(!chosen_by(press("s", Modifiers::empty()), start));
        assert!(chosen_by(mouse(MouseButtonAction::Down), start));
        assert!(chosen_by(touch(TouchEventType::Up), start));
        assert!(!chosen_by(named(NamedKey::Escape), start));
        let mut held = named(NamedKey::Enter);
        if let InputEvent::Keyboard(event) = &mut held.event {
            event.event.repeat = true;
        }
        assert!(!chosen_by(held, start));
        // Otherwise writing a text would give a page many tries.
        assert!(!chosen_by(press("a", Modifiers::empty()), start));
        assert!(!chosen_by(press(" ", Modifiers::empty()), start));
        assert!(!chosen_by(mouse(MouseButtonAction::Up), start));
        assert!(!chosen_by(touch(TouchEventType::Move), start));

        let click = || mouse(MouseButtonAction::Down);
        let time = Duration::from_millis(pref!(dom_transient_activation_duration_ms) as u64);
        assert!(chosen_by(click(), start + time / 2));
        assert!(!chosen_by(click(), start + time));
    }

    #[test]
    fn a_process_is_used_until_the_person_leaves_its_page() {
        let process = ScriptEventLoopId::new();
        let mut input = PersonInput::default();
        input.sent(
            process,
            TEST_WEBVIEW_ID,
            &InputEvent::Keyboard(KeyboardEvent::new_without_event(
                KeyState::Down,
                Key::Named(NamedKey::Shift),
                Code::ShiftLeft,
                Location::Left,
                Modifiers::empty(),
                false,
                false,
            ))
            .into(),
            Instant::now(),
        );
        assert!(!input.take_press(process, Instant::now()));
        assert!(input.is_used(process));
        let key = press("a", Modifiers::empty());
        input.sent(process, TEST_WEBVIEW_ID, &key, Instant::now());
        // Something may have been opened because of it.
        assert!(input.take_press(process, Instant::now()));
        assert!(input.is_used(process) && !input.is_used(ScriptEventLoopId::new()));
        input.left(process);
        assert!(!input.is_used(process));
    }

    #[test]
    fn a_process_only_answers_the_events_that_it_got() {
        let (process, other) = (ScriptEventLoopId::new(), ScriptEventLoopId::new());
        let mut input = PersonInput::default();
        let event = press("a", Modifiers::empty());
        input.sent(process, TEST_WEBVIEW_ID, &event, Instant::now());
        let mut answer = |process| {
            let outcome = InputEventOutcome {
                id: event.id,
                result: Default::default(),
            };
            let mut message = EmbedderMsg::InputEventsHandled(TEST_WEBVIEW_ID, vec![outcome]);
            check(process, &mut message, &FRAME, &mut input, Instant::now()).unwrap();
            let EmbedderMsg::InputEventsHandled(_, outcomes) = message else {
                unreachable!();
            };
            outcomes.len()
        };
        assert_eq!(answer(other), 0);
        assert_eq!(answer(process), 1);
        assert_eq!(answer(process), 0);
    }

    #[test]
    fn refused_pages_still_get_an_answer() {
        let (message, text) = read_clipboard(TEST_WEBVIEW_ID);
        refuse(message);
        assert!(text.recv().unwrap().is_err());

        let (sender, answer) = generic_channel::channel().unwrap();
        refuse(EmbedderMsg::AllowUnload(TEST_WEBVIEW_ID, sender));
        assert!(answer.recv().unwrap() == AllowOrDeny::Allow);

        let (sender, answer) = generic_channel::channel().unwrap();
        let feature = PermissionFeature::Camera;
        refuse(EmbedderMsg::PromptPermission(
            TEST_WEBVIEW_ID,
            feature,
            sender,
        ));
        assert!(answer.recv().unwrap() == AllowOrDeny::Deny);
    }
}
