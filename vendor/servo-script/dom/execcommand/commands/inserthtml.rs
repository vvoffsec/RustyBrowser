/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use html5ever::local_name;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::RangeBinding::RangeMethods;
use script_bindings::codegen::GenericBindings::SelectionBinding::SelectionMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;

use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::element::Element;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::range::Range;
use crate::dom::selection::Selection;
use crate::dom::text::Text;
use crate::formatted::{has_name, nodes_of};
use crate::moving::ends_of;

fn is_named(node: &Node, names: &[&str]) -> bool {
    node.downcast().is_some_and(|it| has_name(it, names))
}

/// A paragraph that has nothing special, so its text can go on in another one.
fn is_simple(node: &Node) -> bool {
    is_named(node, &["div", "li", "p"]) &&
        !node.children().any(|it| it.is_prohibited_paragraph_child())
}

/// Whether only line breaks are in there, and elements without anything.
fn is_empty(cx: &mut JSContext, node: &Node) -> bool {
    !node.traverse_preorder(ShadowIncluding::No).skip(1).any(|it| {
        !it.is::<HTMLBRElement>() &&
            (it.shows_something() ||
                is_named(&it, &["li", "td", "th"]) ||
                it.children_count() == 0 && it.is_visible(cx))
    })
}

fn append(cx: &mut JSContext, parent: &Node, nodes: impl IntoIterator<Item = DomRoot<Node>>) {
    for node in nodes {
        let _ = parent.AppendChild(cx, &node);
    }
}

fn children(node: &Node) -> Vec<DomRoot<Node>> {
    node.children().collect()
}

/// Puts text that isn't in a paragraph into one of its own, and makes items of everything for a list.
fn blocks_of(
    cx: &mut JSContext,
    document: &Document,
    nodes: Vec<DomRoot<Node>>,
    is_list: bool,
) -> Vec<DomRoot<Node>> {
    let wrapper = if is_list { "li" } else { "div" };
    let nodes = nodes.into_iter().flat_map(|it| match is_list && is_named(&it, &["ol", "ul"]) {
        true => children(&it),
        false => vec![it],
    });
    let mut blocks: Vec<DomRoot<Node>> = Vec::new();
    let mut line: Option<DomRoot<Node>> = None;
    for node in nodes {
        if !node.is_prohibited_paragraph_child() {
            let is_space = node
                .downcast::<Text>()
                .is_some_and(|text| text.data().trim().is_empty());
            if line.is_none() && is_space {
                continue;
            }
            let line = line.get_or_insert_with(|| {
                let line = DomRoot::upcast::<Node>(document.create_element(cx, wrapper));
                blocks.push(line.clone());
                line
            });
            let _ = line.AppendChild(cx, &node);
            continue;
        }
        line = None;
        if is_list && !is_named(&node, &["li", "ol", "ul"]) {
            let item = DomRoot::upcast::<Node>(document.create_element(cx, wrapper));
            let content = match is_simple(&node) {
                true => children(&node),
                false => vec![node],
            };
            append(cx, &item, content);
            blocks.push(item);
        } else {
            blocks.push(node);
        }
    }
    blocks
}

/// Only a description of this exists, and other browsers differ in the details. Here the first and the
/// last paragraph go on in the one with the caret, and everything else comes between them.
/// <https://w3c.github.io/editing/docs/execCommand/#the-inserthtml-command>
pub(crate) fn execute_insert_html_command(
    cx: &mut JSContext,
    document: &Document,
    selection: &Selection,
    html: &str,
) -> bool {
    selection.delete_the_selection(
        cx,
        document,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    let (place, _) = selection.start_boundary(cx);
    let Some(host) = place.editing_host_of() else {
        return true;
    };
    let mut around = place.inclusive_ancestors(ShadowIncluding::No);
    let Some(context) = around.find_map(DomRoot::downcast::<Element>) else {
        return true;
    };
    let mut nodes = nodes_of(cx, &context, html);

    // The paragraph with the caret, and what it's in.
    let mut block = None;
    let mut root = host.clone();
    for node in place.inclusive_ancestors(ShadowIncluding::No) {
        if node == host {
            break;
        }
        if node.is_single_line_container() {
            block = Some(node);
            break;
        }
        if node.is_block_node(cx) {
            root = node;
            break;
        }
    }
    if nodes.iter().any(|it| it.is_prohibited_paragraph_child()) {
        let is_list = block.as_ref().is_some_and(|it| is_named(it, &["li"]));
        nodes = blocks_of(cx, document, nodes, is_list);
    }
    if let [only] = &nodes[..] &&
        is_simple(only)
    {
        nodes = children(only);
    }
    let Some(last) = nodes.last().cloned() else {
        return true;
    };

    if !nodes.iter().any(|it| it.is_prohibited_paragraph_child()) {
        // A line break that only keeps the line open isn't needed anymore.
        let line = block.as_ref().unwrap_or(&root);
        if is_empty(cx, line) {
            for node in children(line) {
                node.remove_self(cx);
            }
            let _ = selection.Collapse(cx, Some(line), 0);
        }
        let range = selection
            .active_range(cx)
            .expect("Must always have an active range");
        let all = DomRoot::upcast::<Node>(DocumentFragment::new(cx, document));
        append(cx, &all, nodes);
        if range.InsertNode(cx, &all).is_err() {
            return true;
        }
        move_behind(cx, selection, &last);
        return true;
    }

    // Splits the paragraph at the caret.
    let range = selection
        .active_range(cx)
        .expect("Must always have an active range");
    let (start, offset) = (range.start_container(), range.start_offset());
    let (before, after) = match block {
        Some(before) => {
            let end = before.children_count();
            let rest = Range::new(cx, document, &start, offset, &before, end);
            let Ok(rest) = rest.ExtractContents(cx) else {
                return true;
            };
            let Ok(after) = before.CloneNode(cx, false) else {
                return true;
            };
            if let Some(after) = after.downcast::<Element>() {
                // There can only be one.
                after.remove_attribute_by_name(cx, &local_name!("id"));
            }
            append(cx, &after, [DomRoot::upcast(rest)]);
            let Some(parent) = before.GetParentNode() else {
                return true;
            };
            let _ = parent.InsertBefore(cx, &after, before.GetNextSibling().as_deref());
            (before, after)
        },
        None => {
            // The text isn't in a paragraph yet, so both parts get one.
            let top = |node: &Node| {
                let mut around = node.inclusive_ancestors(ShadowIncluding::No);
                around.find(|it| it.GetParentNode().is_some_and(|it| it == root))
            };
            let number = match top(&start) {
                Some(top) => top.index(),
                None => offset,
            };
            let all = children(&root);
            let is_block = |cx: &mut JSContext, number: usize| {
                all[number].is_block_node(cx) || all[number].is::<HTMLBRElement>()
            };
            let (mut first, mut end) = (number as usize, number as usize);
            while first > 0 && !is_block(cx, first - 1) {
                first -= 1;
            }
            while end < all.len() && !is_block(cx, end) {
                end += 1;
            }
            let rest = Range::new(cx, document, &start, offset, &root, end as u32);
            let Ok(rest) = rest.ExtractContents(cx) else {
                return true;
            };
            let new = |cx: &mut JSContext| {
                DomRoot::upcast::<Node>(document.create_element(cx, "div"))
            };
            let (before, after) = (new(cx), new(cx));
            // The line break at its end was there instead of a paragraph.
            let behind = all.get(end).filter(|it| it.GetParentNode().as_ref() == Some(&root));
            let behind = match behind {
                Some(node) if node.is::<HTMLBRElement>() => {
                    let next = node.GetNextSibling();
                    node.remove_self(cx);
                    next
                },
                other => other.cloned(),
            };
            let _ = root.InsertBefore(cx, &before, behind.as_deref());
            let _ = root.InsertBefore(cx, &after, behind.as_deref());
            let line = all[first..end].iter().filter(|it| it.GetParentNode().as_ref() == Some(&root));
            append(cx, &before, line.cloned().collect::<Vec<_>>());
            append(cx, &after, [DomRoot::upcast(rest)]);
            (before, after)
        },
    };

    let Some(parent) = before.GetParentNode() else {
        return true;
    };
    let (begins, goes_on) = (!is_empty(cx, &before), !is_empty(cx, &after));
    let first = nodes.first().cloned().expect("There are several nodes");
    for node in &nodes {
        let _ = parent.InsertBefore(cx, node, Some(&after));
    }
    if begins && is_simple(&first) {
        append(cx, &before, children(&first));
        first.remove_self(cx);
    }
    if !begins {
        before.remove_self(cx);
    }
    if goes_on && is_simple(&last) && last != first {
        // What was behind the caret now is behind the last paragraph.
        let mark = last.GetLastChild();
        let old = after.GetFirstChild();
        for node in children(&last) {
            let _ = after.InsertBefore(cx, &node, old.as_deref());
        }
        last.remove_self(cx);
        match mark {
            Some(mark) => move_behind(cx, selection, &mark),
            None => {
                let _ = selection.Collapse(cx, Some(&after), 0);
            },
        }
        return true;
    }
    let is_space = |it: &Node| it.downcast::<Text>().is_some_and(|it| it.data().trim().is_empty());
    let mut ends = std::iter::successors(Some(last.clone()), |it| {
        it.rev_children().find(|it| !is_space(it))
    });
    let is_whole = last.shows_something() || ends.any(|it| is_named(&it, &["table"]));
    if !goes_on && !is_whole {
        after.remove_self(cx);
        let (_, end) = ends_of(cx, &last);
        selection.collapse_to_dom_position(cx, &end);
        return true;
    }
    if !goes_on {
        // So that the person can go on behind it.
        for node in children(&after) {
            node.remove_self(cx);
        }
        let line = DomRoot::upcast::<Node>(document.create_element(cx, "br"));
        append(cx, &after, [line]);
        let _ = selection.Collapse(cx, Some(&after), 0);
        return true;
    }
    let end = match is_whole {
        true => ends_of(cx, &after).0,
        false => ends_of(cx, &last).1,
    };
    selection.collapse_to_dom_position(cx, &end);
    true
}

fn move_behind(cx: &mut JSContext, selection: &Selection, node: &Node) {
    // What's inserted is selected, and if it's gone, what was behind it.
    let _ = selection.CollapseToStart(cx);
    if !node.is_connected() {
        return;
    }
    let mut node = DomRoot::from_ref(node);
    // Into the text, so that what's typed next looks the same.
    while !node.shows_something() &&
        let Some(last) = node.GetLastChild()
    {
        node = last;
    }
    let (container, offset) = match node.GetParentNode() {
        _ if node.is::<Text>() => (node.clone(), node.len()),
        Some(parent) => (parent, node.index() + 1),
        None => return,
    };
    let _ = selection.Collapse(cx, Some(&container), offset);
    container.canonicalize_whitespace(cx, offset, false);
}
