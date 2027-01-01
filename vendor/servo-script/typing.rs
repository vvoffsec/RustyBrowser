/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What the keyboard and the clipboard do in the parts of a page that the person can edit, other than
//! text fields: `contenteditable`, as on mail and chat websites.

use std::cell::RefCell;
use std::rc::Rc;

use embedder_traits::{EditingAction, EditingDirection, EditingMotion, ModifySelection};
use js::context::JSContext;
use keyboard_types::{
    Key, KeyState, KeyboardEvent, Modifiers, NamedKey, ShortcutMatcher,
};
use script_bindings::codegen::GenericBindings::HTMLElementBinding::HTMLElementMethods;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::SelectionBinding::SelectionMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use servo_constellation_traits::clip::Clip;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::datatransfer::DataTransfer;
use crate::dom::document::Document;
use crate::dom::document::editing::{ALT_OR_CONTROL, CMD_OR_CONTROL, EditingContext};
use crate::dom::event::Event;
use crate::dom::event::inputevent::{InputEvent, InputEventFlags};
use crate::dom::execcommand::basecommand::CommandName;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::selection::Selection;
use crate::dom::selection_range::RootedSelectionBoundary;
use crate::dom::staticrange::StaticRange;
use crate::dom::text::Text;
use crate::dom::types::HTMLPreElement;
use crate::drag::drag_data_store::{DragDataStore, Mode};
use crate::formatted::cleaned;
use crate::moving::{ends_of, moved, place_in_text, show_caret};

/// What keys do besides Servo's `EditingAction`s.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum MoreActions {
    Undo,
    Redo,
    DeleteWord,
    Bold,
    Italic,
    Underline,
}

pub(crate) fn more_actions(event: &KeyboardEvent) -> Option<MoreActions> {
    let command_and_shift = CMD_OR_CONTROL | Modifiers::SHIFT;
    ShortcutMatcher::new(KeyState::Down, event.key.clone(), event.modifiers)
        .shortcut(CMD_OR_CONTROL, 'Z', || Some(MoreActions::Undo))
        .shortcut(command_and_shift, 'Z', || Some(MoreActions::Redo))
        .optional_shortcut(
            !cfg!(target_os = "macos"),
            Modifiers::CONTROL,
            'Y',
            || Some(MoreActions::Redo),
        )
        .shortcut(ALT_OR_CONTROL, Key::Named(NamedKey::Delete), || {
            Some(MoreActions::DeleteWord)
        })
        .shortcut(CMD_OR_CONTROL, 'B', || Some(MoreActions::Bold))
        .shortcut(CMD_OR_CONTROL, 'I', || Some(MoreActions::Italic))
        .shortcut(CMD_OR_CONTROL, 'U', || Some(MoreActions::Underline))
        .otherwise(|| None)
        .flatten()
}

/// One change of the text, as the page gets told about it.
struct Change<'a> {
    kind: &'static str,
    /// What gets typed.
    data: Option<&'a str>,
    /// What gets pasted.
    pasted: Option<&'a Clip>,
    /// What gets deleted if nothing is selected.
    deletes: Option<(EditingDirection, EditingMotion)>,
}

impl<'a> Change<'a> {
    fn new(kind: &'static str) -> Self {
        Self {
            kind,
            data: None,
            pasted: None,
            deletes: None,
        }
    }

    fn deleting(kind: &'static str, direction: EditingDirection, motion: EditingMotion) -> Self {
        Self {
            deletes: Some((direction, motion)),
            ..Self::new(kind)
        }
    }

    fn writing(kind: &'static str, text: &'a str) -> Self {
        Self {
            data: Some(text),
            ..Self::new(kind)
        }
    }
}

fn is_plain(host: &Node) -> bool {
    host.downcast::<HTMLElement>()
        .is_some_and(|it| &*it.ContentEditable().str() == "plaintext-only")
}

impl Selection {
    fn focus(&self, cx: &mut JSContext) -> Option<RootedSelectionBoundary> {
        Some(RootedSelectionBoundary {
            container: self.GetFocusNode(cx)?,
            offset: self.FocusOffset(cx),
        })
    }

    /// Selects this text, if it ends here.
    fn select_before(&self, cx: &mut JSContext, text: &str, end: &RootedSelectionBoundary) -> bool {
        // Editing can make other spaces of them.
        let units = |text: &str| -> Vec<u16> {
            text.replace('\u{a0}', " ").encode_utf16().collect()
        };
        let wanted = units(text);
        let is_it = end.container.downcast::<Text>().is_some_and(|node| {
            let before = units(&node.data());
            let before = before.get(..end.offset as usize);
            before.is_some_and(|before| before.ends_with(&wanted))
        });
        if is_it {
            let start = RootedSelectionBoundary {
                container: end.container.clone(),
                offset: end.offset - wanted.len() as u32,
            };
            self.set_anchor_and_focus(cx, &start, end);
        }
        is_it
    }

    /// Otherwise, what gets typed would end up beside a paragraph instead of in it, or nowhere if the
    /// caret is in a part that can't be edited.
    fn move_into_text(&self, cx: &mut JSContext, root: &Node) {
        if self.collapsed() &&
            let Some(focus) = self.focus(cx) &&
            !(focus.container.is::<Text>() && focus.container.is_editable_or_editing_host())
        {
            let place = place_in_text(cx, root, focus);
            self.collapse_to_dom_position(cx, &place);
        }
    }

    /// Moves the caret in this element, or the end of the selection.
    pub(crate) fn move_in(
        &self,
        cx: &mut JSContext,
        root: &Node,
        direction: EditingDirection,
        motion: EditingMotion,
        selects: bool,
    ) {
        let Some(focus) = self.focus(cx) else {
            return;
        };
        let by_letters = matches!(
            motion,
            EditingMotion::Character | EditingMotion::Grapheme | EditingMotion::Word
        );
        if !selects && !self.collapsed() && by_letters {
            let _ = match direction {
                EditingDirection::Forward => self.CollapseToEnd(cx),
                EditingDirection::Backward => self.CollapseToStart(cx),
            };
            self.move_into_text(cx, root);
            return;
        }
        let mut x = self.wished_x();
        let to = moved(cx, root, &focus, direction, motion, &mut x);
        if let Some(to) = to {
            let _ = if selects {
                self.Extend(cx, &to.container, to.offset)
            } else {
                self.Collapse(cx, Some(&to.container), to.offset)
            };
        }
        self.set_wished_x(x);
    }
}

impl Document {
    /// The element that the person writes in.
    fn edited_host(&self) -> Option<DomRoot<Node>> {
        let target = self.event_handler().target_for_events_following_focus();
        target.downcast::<Node>()?.editing_host_of()
    }

    /// The element that the person writes in, and the selection in it.
    pub(crate) fn edited(&self, cx: &mut JSContext) -> Option<(DomRoot<Node>, DomRoot<Selection>)> {
        let host = self.edited_host()?;
        let selection = self.GetSelection(cx)?;
        let is_inside = |cx: &mut JSContext| {
            selection.RangeCount() > 0 &&
                host.is_inclusive_ancestor_of(&selection.start_boundary(cx).0) &&
                host.is_inclusive_ancestor_of(&selection.end_boundary(cx).0)
        };
        if !is_inside(cx) {
            let (start, _) = ends_of(cx, &host);
            selection.collapse_to_dom_position(cx, &start);
        }
        // A page can have taken the element away, and then nothing in it can be selected.
        is_inside(cx).then(|| (host.clone(), selection.clone()))
    }

    pub(crate) fn is_editing(&self, cx: &mut JSContext) -> bool {
        self.edited(cx).is_some()
    }

    /// Returns whether anything was done with it.
    pub(crate) fn perform_editing_action(&self, cx: &mut JSContext, action: &EditingAction) -> bool {
        if let EditingAction::EndComposition(text) = action {
            // The selection can be in the next element already, so it isn't touched.
            let Some(host) = self.edited_host() else {
                return false;
            };
            // Pages take this for Firefox, and some editors only finish at this event then.
            let change = Change::writing("insertCompositionText", text);
            self.tell_about(cx, &host, "input", &change, None);
            return true;
        }
        let Some((host, selection)) = self.edited(cx) else {
            // The page's own text can be selected with the keyboard, but not changed.
            if let EditingAction::MoveCursor(direction, motion, ModifySelection::Yes) = action &&
                let Some(selection) = self.selection().filter(|it| !it.collapsed()) &&
                let Some(body) = self.GetBody()
            {
                selection.move_in(cx, body.upcast(), *direction, *motion, true);
                return true;
            }
            return false;
        };
        let (change, command, text) = match action {
            EditingAction::MoveCursor(direction, motion, selects) => {
                let selects = *selects == ModifySelection::Yes;
                selection.move_in(cx, &host, *direction, *motion, selects);
                if let Some(focus) = selection.focus(cx) {
                    show_caret(cx, &host, &focus);
                }
                return true;
            },
            EditingAction::SelectAll |
            EditingAction::Clipboard(_) |
            EditingAction::EndComposition(_) => return false,
            EditingAction::StartComposition => return true,
            EditingAction::InsertCompositionText(text) => {
                selection.move_into_text(cx, &host);
                self.compose(cx, &host, &selection, text);
                return true;
            },
            EditingAction::InsertText(text) => {
                let change = Change::writing("insertText", text);
                (change, CommandName::InsertText, text.as_str())
            },
            EditingAction::InsertParagraph if !is_plain(&host) => {
                let change = Change::new("insertParagraph");
                (change, CommandName::InsertParagraph, "")
            },
            EditingAction::InsertNewline | EditingAction::InsertParagraph => {
                let change = Change::new("insertLineBreak");
                (change, CommandName::InsertLineBreak, "")
            },
            EditingAction::Backspace(motion) => {
                let (kind, motion) = match motion {
                    EditingMotion::Word => ("deleteWordBackward", *motion),
                    EditingMotion::Line | EditingMotion::LineStartOrEnd => {
                        ("deleteSoftLineBackward", EditingMotion::LineStartOrEnd)
                    },
                    _ => ("deleteContentBackward", *motion),
                };
                let change = Change::deleting(kind, EditingDirection::Backward, motion);
                (change, CommandName::Delete, "")
            },
            EditingAction::Delete => {
                let (direction, motion) = (EditingDirection::Forward, EditingMotion::Grapheme);
                let change = Change::deleting("deleteContentForward", direction, motion);
                (change, CommandName::ForwardDelete, "")
            },
        };
        self.change(cx, change, |document, cx| {
            document.take_action_for_command(cx, command, text.into())
        });
        true
    }

    /// Puts what an input method shows now in the place of what it showed before.
    fn compose(&self, cx: &mut JSContext, host: &Node, selection: &Selection, text: &str) {
        let last = self.composed_text();
        if text == last {
            return;
        }
        if !last.is_empty() {
            let caret = selection.focus(cx).filter(|_| selection.collapsed());
            let ends = [self.end_of_composed(), caret];
            let is_found = ends.iter().flatten().any(|end| {
                host.is_inclusive_ancestor_of(&end.container) &&
                    selection.select_before(cx, &last, end)
            });
            // If the page has changed it in the meantime, it stays as the page wants it.
            if !is_found {
                return;
            }
        }
        let command = match text.is_empty() {
            true => CommandName::Delete,
            false => CommandName::InsertText,
        };
        let change = Change::writing("insertCompositionText", text);
        self.change(cx, change, |document, cx| {
            let is_done = document.take_action_for_command(cx, command, text.into());
            // Before the page hears of it and can move the caret.
            let end = document.selection().and_then(|selection| selection.focus(cx));
            document.set_end_of_composed(end);
            is_done
        });
    }

    pub(crate) fn composed_text(&self) -> String {
        self.composed().borrow().clone().unwrap_or_default()
    }

    pub(crate) fn perform_more_actions(&self, cx: &mut JSContext, action: MoreActions) -> bool {
        if !self.is_editing(cx) {
            return false;
        }
        let (kind, command) = match action {
            MoreActions::Undo => ("historyUndo", None),
            MoreActions::Redo => ("historyRedo", None),
            MoreActions::DeleteWord => ("deleteWordForward", Some(CommandName::ForwardDelete)),
            MoreActions::Bold => ("formatBold", Some(CommandName::Bold)),
            MoreActions::Italic => ("formatItalic", Some(CommandName::Italic)),
            MoreActions::Underline => ("formatUnderline", Some(CommandName::Underline)),
        };
        let mut change = Change::new(kind);
        if action == MoreActions::DeleteWord {
            change.deletes = Some((EditingDirection::Forward, EditingMotion::Word));
        }
        self.change(cx, change, |document, cx| match command {
            Some(command) => document.take_action_for_command(cx, command, DOMString::new()),
            None => {
                let edited = document.edited(cx);
                edited.is_some_and(|(host, selection)| {
                    document.undo(cx, &host, &selection, action == MoreActions::Redo)
                })
            },
        });
        true
    }

    /// Takes the selected part out of the text. Returns whether the page wanted that.
    pub(crate) fn cut_in_host(&self, cx: &mut JSContext) -> bool {
        self.change(cx, Change::new("deleteByCut"), |document, cx| {
            document.take_action_for_command(cx, CommandName::Delete, DOMString::new())
        })
    }

    pub(crate) fn paste_in_host(&self, cx: &mut JSContext, clip: &Clip) {
        let change = Change {
            pasted: Some(clip),
            ..Change::new("insertFromPaste")
        };
        self.change(cx, change, |document, cx| {
            let Some((host, selection)) = document.edited(cx) else {
                return false;
            };
            let new_line = match is_plain(&host) {
                true => CommandName::InsertLineBreak,
                false => CommandName::InsertParagraph,
            };
            // In code every space counts, and none of it is formatted.
            let is_code = selection.focus(cx).is_some_and(|focus| {
                let mut around = focus.container.inclusive_ancestors(ShadowIncluding::No);
                around.any(|it| it.is::<HTMLPreElement>())
            });
            if !is_plain(&host) &&
                !(is_code && !clip.text.is_empty()) &&
                let Some(html) = cleaned(cx, document, &clip.html)
            {
                return document.take_action_for_command(cx, CommandName::InsertHtml, html.into());
            }
            if clip.text.is_empty() {
                return false;
            }
            let text = clip.text.replace("\r\n", "\n").replace('\r', "\n");
            for (number, line) in text.split('\n').enumerate() {
                if number > 0 {
                    document.take_action_for_command(cx, new_line, DOMString::new());
                }
                // This also deletes what's selected.
                document.take_action_for_command(cx, CommandName::InsertText, line.into());
            }
            true
        });
    }

    pub(crate) fn correct_in_host(&self, cx: &mut JSContext, word: &str) {
        let change = Change::writing("insertReplacementText", word);
        self.change(cx, change, |document, cx| {
            document.take_action_for_command(cx, CommandName::InsertText, word.into())
        });
    }

    /// Tells the page about a change, makes it if the page doesn't mind, and tells it again. Returns
    /// whether the page didn't mind.
    fn change(
        &self,
        cx: &mut JSContext,
        change: Change,
        make: impl FnOnce(&Self, &mut JSContext) -> bool,
    ) -> bool {
        let Some((host, selection)) = self.edited(cx) else {
            return false;
        };
        selection.move_into_text(cx, &host);
        let deleted = match change.deletes {
            Some((direction, motion)) if selection.collapsed() => selection
                .focus(cx)
                .and_then(|from| {
                    moved(cx, &host, &from, direction, motion, &mut selection.wished_x())
                }),
            _ => None,
        };
        if !self.tell_about(cx, &host, "beforeinput", &change, deleted.as_ref()) {
            return false;
        }
        // The page may have changed anything.
        let Some((host, selection)) = self.edited(cx) else {
            return true;
        };
        self.remember_for_undo(cx, &host, &selection, change.kind, change.data);
        let by_letters = EditingMotion::Grapheme;
        if let Some(to) = deleted.filter(|_| change.deletes.is_some_and(|it| it.1 != by_letters)) &&
            selection.collapsed() &&
            host.is_inclusive_ancestor_of(&to.container)
        {
            let _ = selection.Extend(cx, &to.container, to.offset);
        }
        if make(self, cx) {
            if selection.RangeCount() > 0 {
                self.changed_for_undo(cx, &host, &selection);
            }
            self.tell_about(cx, &host, "input", &change, None);
        }
        if let Some((host, selection)) = self.edited(cx) &&
            let Some(focus) = selection.focus(cx)
        {
            show_caret(cx, &host, &focus);
        }
        true
    }

    /// Returns whether the page lets it happen. `deleted` is the other end of what gets deleted.
    fn tell_about(
        &self,
        cx: &mut JSContext,
        host: &Node,
        name: &'static str,
        change: &Change,
        deleted: Option<&RootedSelectionBoundary>,
    ) -> bool {
        let window = self.window();
        let is_before = name == "beforeinput";
        let mut flags = InputEventFlags::BUBBLES;
        // As in other browsers, a page can't stop an input method.
        let can_refuse = is_before && change.kind != "insertCompositionText";
        flags.set(InputEventFlags::CANCELABLE, can_refuse);
        flags.set(InputEventFlags::COMPOSING, self.composed().borrow().is_some());
        let event = InputEvent::new(
            cx,
            window,
            None,
            name.into(),
            flags,
            Some(window),
            0,
            change.data.map(DOMString::from),
            change.kind.into(),
        );
        if let Some(clip) = change.pasted {
            let mut store = DragDataStore::new();
            store.add_clip(clip);
            store.set_mode(Mode::ReadOnly);
            let data = DataTransfer::new(cx, window, Rc::new(RefCell::new(Some(store))));
            event.set_data_transfer(&data);
        }
        if let Some(selection) = self.selection().filter(|_| is_before) {
            let (mut start, mut end) = (selection.start_boundary(cx), selection.end_boundary(cx));
            if let (Some(deleted), Some((direction, _))) = (deleted, change.deletes) {
                let deleted = (deleted.container.clone(), deleted.offset);
                match direction {
                    EditingDirection::Forward => end = deleted,
                    EditingDirection::Backward => start = deleted,
                }
            }
            let range = StaticRange::new(cx, self, &start.0, start.1, &end.0, end.1);
            event.add_target_range(&range);
        }
        let event = event.upcast::<Event>();
        event.set_composed(true);
        event.fire(cx, host.upcast())
    }
}

/// Undoes or redoes a change in a text field, too.
pub(crate) fn do_more(cx: &mut JSContext, context: &EditingContext, action: MoreActions) -> bool {
    match context {
        EditingContext::Document(document) => document.perform_more_actions(cx, action),
        EditingContext::TextControl(element) => {
            element.text_control_element().perform_more_actions(cx, action)
        },
    }
}
