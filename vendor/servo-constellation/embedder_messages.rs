/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What a page process may ask of the window around the page, such as showing a question or using
//! the clipboard.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use embedder_traits::{
    AllowOrDeny, ClipboardAction, EmbedderControlRequest, EmbedderMsg, GeolocationError,
    InputEvent, InputEventAndId, InputEventId, MouseButtonAction, SimpleDialogRequest,
    TouchEventType,
};
use keyboard_types::{Key, KeyState, Modifiers, NamedKey, ShortcutMatcher};
use servo_base::id::{PipelineId, ScriptEventLoopId, WebViewId};
use servo_config::pref;

type Refused = &'static str;

const OTHER_TAB: Refused = "it's about a tab without a page of the process";
const NOT_MAIN_PAGE: Refused = "only the main page of the tab may send it";
const OTHER_PAGE: Refused = "it's about a page in another process";
const NOT_ASKED: Refused = "the person didn't press the keys for it";

/// How long a page may use the clipboard after the person pressed the keys for it.
const CLIPBOARD_TIME: Duration = Duration::from_secs(5);

/// What the constellation knows about the pages of one process.
pub(crate) trait Pages {
    /// The tab that a page of the process is in. None for pages of other processes.
    fn tab_of(&self, page: PipelineId) -> Option<WebViewId>;
    fn has_page_in(&self, tab: WebViewId) -> bool;
    /// The page of the process that fills the tab, instead of being in a frame.
    fn main_page(&self, tab: WebViewId) -> Option<MainPage>;
    fn was_opened_by_page(&self, tab: WebViewId) -> bool;
}

pub(crate) enum MainPage {
    Shown,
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
    }

    pub(crate) fn chose(&mut self, process: ScriptEventLoopId, now: Instant) {
        self.choices.insert(process, now);
    }

    /// Whether the person has just chosen something in one of the pages of a process. This is what
    /// <https://html.spec.whatwg.org/multipage/#transient-activation> is for, but stricter, also for
    /// the header `Sec-Fetch-User`.
    pub(crate) fn has_chosen(&self, process: ScriptEventLoopId, now: Instant) -> bool {
        let time = pref!(dom_transient_activation_duration_ms).max(0) as u64;
        self.choices.get(&process).is_some_and(|chosen| {
            now.saturating_duration_since(*chosen) < Duration::from_millis(time)
        })
    }

    /// Each choice is good for opening one page. Otherwise a page could try many websites after one
    /// click, and see at which ones the person is asked to unlock their sign-ins.
    pub(crate) fn take_choice(&mut self, process: ScriptEventLoopId, now: Instant) -> bool {
        let has_chosen = self.has_chosen(process, now);
        self.choices.remove(&process);
        has_chosen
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

/// Whether the person may want to open something with this. Pages count all keys but Escape:
/// <https://html.spec.whatwg.org/multipage/#activation-triggering-input-event>. But whoever writes a
/// text doesn't choose anything with each letter or space.
fn is_choice(event: &InputEvent) -> bool {
    match event {
        InputEvent::Keyboard(event) => {
            event.event.state == KeyState::Down
                && event.event.key == Key::Named(NamedKey::Enter)
                && !event.event.repeat
        }
        InputEvent::MouseButton(event) => matches!(event.action, MouseButtonAction::Down),
        InputEvent::Touch(event) => matches!(event.event_type, TouchEventType::Up),
        _ => false,
    }
}

/// These are the keys that Servo's pages use the clipboard for.
fn clipboard_action(event: &InputEvent) -> Option<ClipboardAction> {
    let event = match event {
        InputEvent::EditingAction(action) => return Some(*action),
        InputEvent::Keyboard(event) => &event.event,
        _ => return None,
    };
    let command = if cfg!(target_os = "macos") {
        Modifiers::META
    } else {
        Modifiers::CONTROL
    };
    ShortcutMatcher::new(event.state, event.key.clone(), event.modifiers)
        .shortcut(command, 'C', || Some(ClipboardAction::Copy))
        .shortcut(command, 'X', || Some(ClipboardAction::Cut))
        .shortcut(command, 'V', || Some(ClipboardAction::Paste))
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
    let has_page_in = |tab| pages.has_page_in(tab).then_some(()).ok_or(OTHER_TAB);
    let main_page = |tab| match pages.main_page(tab) {
        Some(MainPage::Shown) => Ok(Decision::Pass),
        Some(MainPage::Loading(page)) => Ok(Decision::WaitFor(page)),
        None => Err(NOT_MAIN_PAGE),
    };

    match message {
        EmbedderMsg::Status(tab, _)
        | EmbedderMsg::SetCursor(tab, _)
        | EmbedderMsg::NotifyFullscreenStateChanged(tab, _)
        | EmbedderMsg::ShowConsoleApiMessage(Some(tab), ..) => has_page_in(*tab)?,
        // Some kinds of workers don't know their tab.
        EmbedderMsg::ShowConsoleApiMessage(None, ..) => {}

        EmbedderMsg::SetFavicon(tab, _) | EmbedderMsg::NotifyLoadStatusChanged(tab, _) => {
            return main_page(*tab);
        }

        // The person sees these as questions from the site in the address bar, so frames of other
        // sites can't ask them.
        EmbedderMsg::PromptPermission(tab, ..) | EmbedderMsg::RequestPermission(tab, ..) => {
            return main_page(*tab);
        }
        EmbedderMsg::ShowSimpleDialog(tab, dialog) => {
            let (SimpleDialogRequest::Alert { id, .. }
            | SimpleDialogRequest::Confirm { id, .. }
            | SimpleDialogRequest::Prompt { id, .. }) = dialog;
            if id.webview_id != *tab || pages.tab_of(id.pipeline_id) != Some(*tab) {
                return Err(OTHER_PAGE);
            }
            return main_page(*tab);
        }

        EmbedderMsg::MoveTo(tab, _) | EmbedderMsg::ResizeTo(tab, _) => {
            if !pages.was_opened_by_page(*tab) {
                return Err("only windows that a page opened can be moved by a page");
            }
            return main_page(*tab);
        }

        EmbedderMsg::GetClipboardText(tab, _) => {
            has_page_in(*tab)?;
            if !input.take_paste(from, now) {
                return Err(NOT_ASKED);
            }
        }
        EmbedderMsg::SetClipboardText(tab, _) | EmbedderMsg::ClearClipboard(tab) => {
            has_page_in(*tab)?;
            if !input.may_copy(from, now) {
                return Err(NOT_ASKED);
            }
        }

        EmbedderMsg::ShowEmbedderControl(id, rect, request) => {
            if pages.tab_of(id.pipeline_id) != Some(id.webview_id)
                || rect.pipeline_id != id.pipeline_id
            {
                return Err(OTHER_PAGE);
            }
            if matches!(request, EmbedderControlRequest::FilePicker(_)) {
                return Err("pages ask for files in another way");
            }
        }
        EmbedderMsg::HideEmbedderControl(id) => {
            if pages.tab_of(id.pipeline_id) != Some(id.webview_id) {
                return Err(OTHER_PAGE);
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

        // The time until the window's thread answers would tell what other sites do.
        EmbedderMsg::GetWindowRect(..)
        | EmbedderMsg::GetScreenMetrics(..)
        | EmbedderMsg::AllowUnload(..) => return Err("pages may not wait for the window"),

        // Either only the browser itself sends these, or they're for something that is turned off:
        // notifications, locations, protocol handlers, Bluetooth, screen readers and gamepads.
        _ => return Err("pages have no use for it in this browser"),
    }
    Ok(Decision::Pass)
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
        AlertResponse, Cursor, EmbedderControlId, FilePickerRequest, InputEventOutcome,
        KeyboardEvent, LoadStatus, MouseButton, MouseButtonEvent, PermissionFeature, PipelineRect,
        TooltipRequest, TouchEvent, TouchId, TouchPointerType, WebViewPoint,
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
        opened_by_page: bool,
    }

    const MAIN: OnePage = OnePage {
        main_page: Some(|| MainPage::Shown),
        opened_by_page: false,
    };
    const LOADING: OnePage = OnePage {
        main_page: Some(|| MainPage::Loading(TEST_PIPELINE_ID)),
        opened_by_page: false,
    };
    const FRAME: OnePage = OnePage {
        main_page: None,
        opened_by_page: false,
    };

    impl Pages for OnePage {
        fn tab_of(&self, page: PipelineId) -> Option<WebViewId> {
            (page == TEST_PIPELINE_ID).then_some(TEST_WEBVIEW_ID)
        }

        fn has_page_in(&self, tab: WebViewId) -> bool {
            tab == TEST_WEBVIEW_ID
        }

        fn main_page(&self, tab: WebViewId) -> Option<MainPage> {
            self.main_page
                .filter(|_| self.has_page_in(tab))
                .map(|page| page())
        }

        fn was_opened_by_page(&self, _: WebViewId) -> bool {
            self.opened_by_page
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

    fn command() -> Modifiers {
        if cfg!(target_os = "macos") {
            Modifiers::META
        } else {
            Modifiers::CONTROL
        }
    }

    type Text = Result<String, String>;

    fn read_clipboard(tab: WebViewId) -> (EmbedderMsg, GenericReceiver<Text>) {
        let (answer, text) = GenericCallback::new_blocking().unwrap();
        (EmbedderMsg::GetClipboardText(tab, answer), text)
    }

    #[test]
    fn a_process_only_speaks_for_its_own_tabs() {
        let messages: [fn(WebViewId) -> EmbedderMsg; 2] = [
            |tab| EmbedderMsg::Status(tab, None),
            |tab| EmbedderMsg::SetCursor(tab, Cursor::Default),
        ];
        for message in messages {
            assert_eq!(decide(&FRAME, message(TEST_WEBVIEW_ID)), Ok(Decision::Pass));
            assert_eq!(decide(&FRAME, message(other_tab())), Err(OTHER_TAB));
            assert_eq!(decide(&MAIN, message(other_tab())), Err(OTHER_TAB));
        }
    }

    #[test]
    fn no_page_waits_for_the_window() {
        let tab = TEST_WEBVIEW_ID;
        let messages = [
            EmbedderMsg::GetWindowRect(tab, generic_channel::channel().unwrap().0),
            EmbedderMsg::GetScreenMetrics(tab, generic_channel::channel().unwrap().0),
            EmbedderMsg::AllowUnload(tab, generic_channel::channel().unwrap().0),
        ];
        for message in messages {
            assert!(decide(&MAIN, message).is_err());
        }
    }

    #[test]
    fn only_the_main_page_speaks_for_the_tab() {
        let messages: [fn(WebViewId) -> EmbedderMsg; 4] = [
            |tab| EmbedderMsg::SetFavicon(tab, None),
            |tab| EmbedderMsg::NotifyLoadStatusChanged(tab, LoadStatus::Complete),
            |tab| {
                let answer = generic_channel::channel().unwrap().0;
                EmbedderMsg::PromptPermission(tab, PermissionFeature::Camera, answer)
            },
            |tab| alert(tab, TEST_PIPELINE_ID),
        ];
        for message in messages {
            assert_eq!(decide(&MAIN, message(TEST_WEBVIEW_ID)), Ok(Decision::Pass));
            assert!(decide(&FRAME, message(TEST_WEBVIEW_ID)).is_err());
            assert!(decide(&MAIN, message(other_tab())).is_err());
            // The tab still shows another page.
            assert_eq!(
                decide(&LOADING, message(TEST_WEBVIEW_ID)),
                Ok(Decision::WaitFor(TEST_PIPELINE_ID))
            );
        }
        assert!(decide(&MAIN, alert(TEST_WEBVIEW_ID, other_page())).is_err());
    }

    #[test]
    fn only_windows_that_a_page_opened_can_be_moved() {
        let popup = OnePage {
            opened_by_page: true,
            ..MAIN
        };
        let resize = || EmbedderMsg::ResizeTo(TEST_WEBVIEW_ID, Default::default());
        assert_eq!(decide(&popup, resize()), Ok(Decision::Pass));
        assert!(decide(&MAIN, resize()).is_err());
    }

    #[test]
    fn controls_belong_to_a_page_of_the_process() {
        let show = |tab, page, rect_page, request| {
            let rect = PipelineRect {
                rect: Rect::zero(),
                pipeline_id: rect_page,
            };
            decide(
                &FRAME,
                EmbedderMsg::ShowEmbedderControl(control(tab, page), rect, request),
            )
        };
        let tooltip = || {
            EmbedderControlRequest::Tooltip(TooltipRequest {
                text: "Hello".to_owned(),
            })
        };
        let (tab, page) = (TEST_WEBVIEW_ID, TEST_PIPELINE_ID);
        assert_eq!(show(tab, page, page, tooltip()), Ok(Decision::Pass));
        assert!(show(other_tab(), page, page, tooltip()).is_err());
        assert!(show(tab, other_page(), page, tooltip()).is_err());
        assert!(show(tab, page, other_page(), tooltip()).is_err());
        let files = EmbedderControlRequest::FilePicker(FilePickerRequest {
            origin: servo_url::ImmutableOrigin::new_opaque(),
            current_paths: vec![],
            filter_patterns: vec![],
            allow_select_multiple: false,
            accept_current_paths_for_testing: true,
            select_directory: false,
        });
        assert!(show(tab, page, page, files).is_err());
        let hide = |page| decide(&FRAME, EmbedderMsg::HideEmbedderControl(control(tab, page)));
        assert_eq!(hide(page), Ok(Decision::Pass));
        assert!(hide(other_page()).is_err());
    }

    #[test]
    fn what_the_browser_doesnt_use_is_refused() {
        let (answer, _) = generic_channel::channel().unwrap();
        assert!(decide(&MAIN, EmbedderMsg::RequestDevtoolsConnection(answer)).is_err());
        let started = EmbedderMsg::OnDevtoolsStarted(Ok(1), String::new());
        assert!(decide(&MAIN, started).is_err());
        let title = EmbedderMsg::ChangePageTitle(TEST_WEBVIEW_ID, Some("Hello".to_owned()));
        assert!(decide(&MAIN, title).is_err());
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
        let mut release = press("v", command());
        if let InputEvent::Keyboard(event) = &mut release.event {
            event.event.state = KeyState::Up;
        }
        for event in [
            press("v", Modifiers::empty()),
            press("c", command()),
            release,
        ] {
            input.sent(process, TEST_WEBVIEW_ID, &event, start);
        }
        assert!(!read(&mut input, process, TEST_WEBVIEW_ID, start));

        input.sent(process, TEST_WEBVIEW_ID, &press("v", command()), start);
        input.sent(process, TEST_WEBVIEW_ID, &press("V", command()), start);
        assert!(!read(&mut input, other, TEST_WEBVIEW_ID, start));
        assert!(!read(&mut input, process, other_tab(), start));
        assert!(read(&mut input, process, TEST_WEBVIEW_ID, start));
        assert!(read(&mut input, process, TEST_WEBVIEW_ID, start));
        assert!(!read(&mut input, process, TEST_WEBVIEW_ID, start));

        // The page can't keep it for later.
        input.sent(process, TEST_WEBVIEW_ID, &press("v", command()), start);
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
        input.sent(process, TEST_WEBVIEW_ID, &press("v", command()), start);
        assert!(!write(&mut input, start));
        for key in ["c", "x"] {
            let mut input = PersonInput::default();
            input.sent(process, TEST_WEBVIEW_ID, &press(key, command()), start);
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
        let named = |key| {
            let mut event = press("a", Modifiers::empty());
            if let InputEvent::Keyboard(event) = &mut event.event {
                event.event.key = Key::Named(key);
            }
            event
        };
        assert!(chosen_by(named(NamedKey::Enter), start));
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
