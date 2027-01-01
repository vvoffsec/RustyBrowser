/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Takes back what the person did in a part of the page that they can edit, and does it again. Text
//! fields have their own steps, see `text_input.rs`.

use std::hash::{Hash, Hasher};

use js::context::{JSContext, NoGC};
use rustc_hash::FxHasher;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::{Dom, DomRoot};

use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::element::Element;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{CloneChildrenFlag, Node};
use crate::dom::selection::Selection;
use crate::dom::selection_range::RootedSelectionBoundary;

/// Parts of this many elements are remembered, such as the subject and the text of a mail.
const HOSTS: usize = 4;
/// This many steps of each.
pub(crate) const STEPS: usize = 100;
/// All steps together have at most this many bytes, or a large picture in a mail would fill the memory
/// with its copies. The last step always stays.
pub(crate) const MOST: usize = 20_000_000;

/// A place, as the number of the child in each element on the way there.
#[derive(Clone, Default, JSTraceable, MallocSizeOf, PartialEq)]
struct Path(Vec<u32>, u32);

/// What an element had in it, and where its selection began and ended.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct Shot {
    content: Dom<DocumentFragment>,
    selected: (Path, Path),
    size: usize,
}

/// Frees what large copies hold. The garbage collector doesn't know how much that is, so it may not
/// come for a long time.
fn forget(no_gc: &NoGC, shots: impl IntoIterator<Item = Shot>) {
    for shot in shots {
        forget_content(no_gc, shot.content.upcast());
    }
}

/// Nobody may be able to reach the content anymore.
fn forget_content(no_gc: &NoGC, content: &Node) {
    for node in content.traverse_preorder_unrooted(no_gc, ShadowIncluding::No) {
        if let Some(text) = node.downcast::<CharacterData>() {
            text.forget_data(no_gc);
        }
        if let Some(element) = node.downcast::<Element>() {
            while !element.attrs().borrow().is_empty() {
                element.attrs().remove(0);
            }
        }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Steps {
    host: Dom<Node>,
    undo: Vec<Shot>,
    redo: Vec<Shot>,
    /// How the content and the selection were after the last change. Once the page changes the content
    /// itself, the steps don't fit anymore.
    content: u64,
    selected: (Path, Path),
    /// Typed letters are one step, up to the next word.
    kind: String,
}

fn path(host: &Node, place: (DomRoot<Node>, u32)) -> Path {
    let (node, offset) = place;
    let mut numbers = Vec::new();
    let mut at = node;
    while *at != *host {
        numbers.push(at.index());
        let Some(parent) = at.GetParentNode() else {
            break;
        };
        at = parent;
    }
    numbers.reverse();
    Path(numbers, offset)
}

fn place(host: &Node, path: &Path) -> Option<RootedSelectionBoundary> {
    let mut container = DomRoot::from_ref(host);
    for number in &path.0 {
        container = container.children().nth(*number as usize)?;
    }
    let offset = path.1.min(container.len());
    Some(RootedSelectionBoundary { container, offset })
}

/// A number that changes with the content. The nodes' versions also change when they get selected.
fn content(no_gc: &NoGC, host: &Node) -> u64 {
    let mut number = FxHasher::default();
    for node in host.traverse_preorder_unrooted(no_gc, ShadowIncluding::No).skip(1) {
        node.children_count().hash(&mut number);
        if let Some(text) = node.downcast::<CharacterData>() {
            text.data().hash(&mut number);
        }
        if let Some(element) = node.downcast::<Element>() {
            element.local_name().hash(&mut number);
            for attribute in element.attrs().borrow().iter() {
                attribute.local_name().hash(&mut number);
                attribute.value().hash(&mut number);
            }
        }
    }
    number.finish()
}

/// About how many bytes a copy of the content needs.
fn size(no_gc: &NoGC, host: &Node) -> usize {
    let nodes = host.traverse_preorder_unrooted(no_gc, ShadowIncluding::No);
    nodes
        .map(|node| {
            let text = node.downcast::<CharacterData>().map_or(0, |text| text.data().len());
            let attributes = node.downcast::<Element>().map_or(0, |element| {
                let attributes = element.attrs().borrow();
                attributes.iter().map(|it| 50 + it.value().len()).sum()
            });
            300 + text + attributes
        })
        .sum()
}

fn selected(cx: &mut JSContext, host: &Node, selection: &Selection) -> (Path, Path) {
    let (start, end) = (selection.start_boundary(cx), selection.end_boundary(cx));
    (path(host, start), path(host, end))
}

impl Document {
    /// A copy that doesn't do anything: no picture gets loaded, and no script runs.
    fn copy_of(&self, cx: &mut JSContext, host: &Node) -> DomRoot<DocumentFragment> {
        let document = self.appropriate_template_contents_owner_document(cx);
        let content = DocumentFragment::new(cx, &document);
        for child in host.children() {
            let flag = CloneChildrenFlag::CloneChildren;
            let copy = Node::clone(cx, &child, Some(&document), flag, None);
            let _ = content.upcast::<Node>().AppendChild(cx, &copy);
        }
        content
    }

    /// Before a change.
    pub(crate) fn remember_for_undo(
        &self,
        cx: &mut JSContext,
        host: &Node,
        selection: &Selection,
        kind: &str,
        typed: Option<&str>,
    ) {
        if kind.starts_with("history") {
            return;
        }
        let content = content(cx.no_gc(), host);
        let selected = selected(cx, host, selection);
        {
            let mut all = self.undo_steps().borrow_mut();
            if let Some(steps) = all.iter_mut().find(|steps| *steps.host == *host) {
                if steps.content != content {
                    forget(cx.no_gc(), steps.undo.drain(..));
                }
                forget(cx.no_gc(), steps.redo.drain(..));
                let is_word = typed.is_none_or(|it| !it.starts_with(char::is_whitespace));
                let is_same = steps.kind == kind && steps.selected == selected;
                let can_go_on = kind == "insertText" || kind.starts_with("deleteContent");
                // The same word with more letters.
                let is_composing =
                    kind == "insertCompositionText" && !self.composed_text().is_empty();
                if (is_composing || can_go_on && is_word && is_same) && !steps.undo.is_empty() {
                    return;
                }
            }
        }
        let copy = self.copy_of(cx, host);
        let size = size(cx.no_gc(), host);
        let mut all = self.undo_steps().borrow_mut();
        let number = all.iter().position(|steps| *steps.host == *host);
        let number = number.unwrap_or_else(|| {
            if all.len() == HOSTS {
                let oldest = all.remove(0);
                forget(cx.no_gc(), oldest.undo.into_iter().chain(oldest.redo));
            }
            all.push(Steps {
                host: Dom::from_ref(host),
                undo: Vec::new(),
                redo: Vec::new(),
                content,
                selected: Default::default(),
                kind: String::new(),
            });
            all.len() - 1
        });
        let steps = &mut all[number];
        if steps.undo.len() == STEPS {
            forget(cx.no_gc(), [steps.undo.remove(0)]);
        }
        steps.kind = kind.into();
        steps.undo.push(Shot {
            content: Dom::from_ref(&copy),
            selected,
            size,
        });
        // The oldest steps go first, and those of the element that is written in now at last.
        let sum = |all: &[Steps]| -> usize {
            let shots = all.iter().flat_map(|steps| steps.undo.iter().chain(&steps.redo));
            shots.map(|shot| shot.size).sum()
        };
        let mut too_much = sum(&all).saturating_sub(MOST);
        all.rotate_left(number + 1);
        let now = all.len() - 1;
        for (number, steps) in all.iter_mut().enumerate() {
            while too_much > 0 && steps.undo.len() > usize::from(number == now) {
                let oldest = steps.undo.remove(0);
                too_much = too_much.saturating_sub(oldest.size);
                forget(cx.no_gc(), [oldest]);
            }
        }
    }

    /// After a change.
    pub(crate) fn changed_for_undo(&self, cx: &mut JSContext, host: &Node, selection: &Selection) {
        let selected = selected(cx, host, selection);
        let mut all = self.undo_steps().borrow_mut();
        if let Some(steps) = all.iter_mut().find(|steps| *steps.host == *host) {
            steps.content = content(cx.no_gc(), host);
            steps.selected = selected;
        }
    }

    /// Returns whether there was anything to take back, or to do again.
    pub(crate) fn undo(
        &self,
        cx: &mut JSContext,
        host: &Node,
        selection: &Selection,
        again: bool,
    ) -> bool {
        let is_known = {
            let mut all = self.undo_steps().borrow_mut();
            let content = content(cx.no_gc(), host);
            let steps = all.iter_mut().find(|steps| *steps.host == *host);
            steps.is_some_and(|it| {
                if it.content != content {
                    forget(cx.no_gc(), it.undo.drain(..).chain(it.redo.drain(..)));
                }
                !if again { &it.redo } else { &it.undo }.is_empty()
            })
        };
        if !is_known {
            return false;
        }
        let now = self.copy_of(cx, host);
        let now = Shot {
            content: Dom::from_ref(&now),
            selected: selected(cx, host, selection),
            size: size(cx.no_gc(), host),
        };
        let (content, (start, end)) = {
            let mut all = self.undo_steps().borrow_mut();
            let Some(steps) = all.iter_mut().find(|steps| *steps.host == *host) else {
                return false;
            };
            steps.kind.clear();
            let (from, to) = match again {
                true => (&mut steps.redo, &mut steps.undo),
                false => (&mut steps.undo, &mut steps.redo),
            };
            let Some(shot) = from.pop() else {
                return false;
            };
            to.push(now);
            (shot.content.as_rooted(), shot.selected)
        };

        // What's the same stays as it is, because the page may know it.
        let is_same = |(old, new): &(DomRoot<Node>, DomRoot<Node>)| old.IsEqualNode(Some(new));
        let content = content.upcast::<Node>();
        let first = host.children().zip(content.children());
        let first = first.take_while(is_same).count();
        let most = host.children_count().min(content.children_count()) as usize - first;
        let last = host.rev_children().zip(content.rev_children());
        let last = last.take(most).take_while(is_same).count();
        let changed = |node: &Node| -> Vec<_> {
            let count = node.children_count() as usize - first - last;
            node.children().skip(first).take(count).collect()
        };
        let (old, new) = (changed(host), changed(content));
        if old.is_empty() && new.is_empty() {
            // Such as a word from an input method that the person gave up.
            forget_content(cx.no_gc(), content);
            return self.undo(cx, host, selection, again);
        }
        let behind = host.children().nth(first + old.len());
        for node in old {
            let _ = host.RemoveChild(cx, &node);
        }
        for node in new {
            let _ = host.InsertBefore(cx, &node, behind.as_deref());
        }
        // These parts are the same in the page.
        forget_content(cx.no_gc(), content);
        if let (Some(start), Some(end)) = (place(host, &start), place(host, &end)) {
            selection.set_anchor_and_focus(cx, &start, &end);
        }
        true
    }
}
