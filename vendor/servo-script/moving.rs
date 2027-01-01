/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Moves the caret through text that the person can edit in a page, and finds out what a key deletes.

use std::cmp::Ordering;

use app_units::{Au, MAX_AU};
use embedder_traits::{EditingDirection, EditingMotion};
use euclid::Rect;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::ElementBinding::ScrollLogicalPosition;
use script_bindings::codegen::GenericBindings::HTMLElementBinding::HTMLElementMethods;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use servo_base::text::{RangeAny, Utf8CodeUnits, Utf32CodeUnits};
use servo_base::{Rope, RopeMovement};
use style::values::specified::box_::DisplayOutside;
use style_traits::CSSPixel;

use crate::dom::characterdata::CharacterData;
use crate::dom::element::Element;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::iterators::{PrePostIteration, ShadowIncluding};
use crate::dom::node::{Node, NodeTraits};
use crate::dom::selection::UsedUserSelect;
use crate::dom::selection_range::RootedSelectionBoundary;
use crate::dom::types::{HTMLParagraphElement, HTMLTableCellElement};
use crate::finding::{Run, in_page, place, scroll_to};

/// Stands for a picture or a button in the text.
const THING: char = '\u{FFFC}';

/// After End, the caret stays at the ends of lines while it moves by lines.
const LINE_END: Au = MAX_AU;

type Area = Rect<Au, CSSPixel>;

enum Kind {
    Text,
    /// Something that the caret can only be before or after.
    Thing,
    /// The caret is before it, because what's after it is in the next line.
    LineBreak,
    /// A block without any text.
    Empty,
}

/// Where the caret can be: in a text, or around something else. The range has all its places, as
/// numbers of the letters behind them, and its end counts too.
struct Piece {
    run: Run<DomRoot<Node>>,
    kind: Kind,
}

/// The text of an element, with a new line around each block.
pub(crate) struct Text {
    letters: Vec<char>,
    pieces: Vec<Piece>,
}

/// The first number up to `end` that this is true for. It stays true for all after it.
fn first(end: usize, is_true: impl Fn(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, end);
    while low < high {
        let middle = (low + high) / 2;
        if is_true(middle) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    low
}

/// Whether the caret can't get into this element. What can't be edited still has text to copy.
fn is_thing(element: &Element, is_for_copying: bool) -> bool {
    let Some(html) = element.downcast::<HTMLElement>() else {
        // A drawing or a formula.
        return !is_for_copying;
    };
    let name = element.local_name();
    let names = [
        "audio", "canvas", "iframe", "meter", "object", "progress", "select", "textarea",
        "video",
    ];
    element.is_void() ||
        names.iter().any(|it| **name == **it) ||
        !is_for_copying &&
            (&**name == "button" || &*html.ContentEditable().str() == "false")
}

impl Piece {
    /// Where this begins.
    fn start(&self) -> RootedSelectionBoundary {
        match self.kind {
            Kind::Text | Kind::Empty => RootedSelectionBoundary::start_of(&self.run.node),
            Kind::Thing | Kind::LineBreak => self.beside(0),
        }
    }

    fn beside(&self, after: u32) -> RootedSelectionBoundary {
        let node = &self.run.node;
        match node.GetParentNode() {
            Some(parent) => RootedSelectionBoundary {
                container: parent,
                offset: node.index() + after,
            },
            None => RootedSelectionBoundary::start_of(node),
        }
    }

    /// The last place of the caret here.
    fn last(&self) -> usize {
        match self.kind {
            Kind::LineBreak => self.run.range.start,
            _ => self.run.range.end,
        }
    }

    /// How many letters are shown of the first `written` ones. White space can collapse, and a
    /// letter can become two in capitals.
    fn shown(&self, written: usize) -> usize {
        let data = self.run.node.downcast::<CharacterData>();
        let range = RangeAny::new(None, Some(Utf32CodeUnits(written as u32)));
        let shown = data.and_then(|data| data.rendered_text(range));
        shown.map_or(0, |shown| shown.chars().count())
    }

    /// Where a shown letter is in the written text, counted in UTF-16, as scripts do. In the middle
    /// of a letter that became two, it's the end of that letter or its start.
    fn written(&self, shown: usize, is_forward: bool) -> u32 {
        let Some(data) = self.run.node.downcast::<CharacterData>() else {
            return 0;
        };
        let data = data.data();
        let end = data.chars().count();
        let letters = if shown == self.run.range.len() {
            first(end, |it| self.shown(it) >= shown)
        } else {
            let next = first(end, |it| self.shown(it) > shown);
            let is_inside = next > 0 && self.shown(next - 1) < shown;
            if is_inside && is_forward { next } else { next.saturating_sub(1) }
        };
        data.chars().take(letters).map(|it| it.len_utf16() as u32).sum()
    }
}

impl Text {
    pub(crate) fn of(cx: &mut JSContext, root: &Node) -> Self {
        Self::new(cx, root, false)
    }

    fn new(cx: &mut JSContext, root: &Node, is_for_copying: bool) -> Self {
        // So that the layout is up to date.
        root.content_box(cx);
        let no_gc = cx.no_gc();
        let mut letters = Vec::new();
        let mut pieces: Vec<Piece> = Vec::new();
        // For each element around the current node: whether it's a part of a line, and how many
        // pieces were before it.
        let mut around = Vec::new();
        let mut nodes = root.following_flat_tree_nodes_unrooted(no_gc);
        let mut next = nodes.next();
        while let Some(step) = next {
            match step {
                PrePostIteration::Enter(node) => {
                    let start = letters.len();
                    let mut add = |range, kind| {
                        let node = node.as_rooted();
                        pieces.push(Piece {
                            run: Run { range, node },
                            kind,
                        });
                    };
                    if let Some(element) = node.downcast::<Element>() {
                        let style = element.style_without_reflow();
                        let style = style.filter(|style| !style.get_box().display.is_none());
                        let is_in_line = style.as_ref().is_none_or(|style| {
                            let display = style.get_box().display;
                            display.is_line_participant() ||
                                **node != *root && display.outside() == DisplayOutside::Inline
                        });
                        if !is_in_line {
                            letters.push('\n');
                        }
                        let start = letters.len();
                        let is_break = node.is::<HTMLBRElement>();
                        let is_thing = **node != *root && is_thing(element, is_for_copying);
                        if style.is_some() && is_break {
                            add(start..start + 1, Kind::LineBreak);
                            letters.push('\n');
                        } else if style.is_some() && is_thing {
                            let area = node.border_box_without_reflow().unwrap_or_default();
                            if area.size.width > Au(0) {
                                add(start..start + 1, Kind::Thing);
                                letters.push(THING);
                            }
                        }
                        around.push((is_in_line, pieces.len()));
                        if style.is_none() || is_break || is_thing {
                            next = nodes.next_skipping_subtree();
                            continue;
                        }
                    } else if let Some(shown) = node
                        .downcast::<CharacterData>()
                        .and_then(|data| data.rendered_text(RangeAny::new(None, None)))
                        .filter(|shown| !shown.is_empty())
                    {
                        letters.extend(shown.chars());
                        add(start..letters.len(), Kind::Text);
                    }
                },
                PrePostIteration::Leave(node) => {
                    if node.is::<Element>() &&
                        let Some((false, before)) = around.pop()
                    {
                        let is_shown = || {
                            let area = node.border_box_without_reflow().unwrap_or_default();
                            **node == *root || area.size.height > Au(0)
                        };
                        let has_thing = pieces.last().is_some_and(|piece| *piece.run.node == **node);
                        if pieces.len() == before && !has_thing && is_shown() {
                            pieces.push(Piece {
                                run: Run {
                                    range: letters.len()..letters.len(),
                                    node: node.as_rooted(),
                                },
                                kind: Kind::Empty,
                            });
                        }
                        letters.push('\n');
                    }
                    if **node == *root {
                        break;
                    }
                },
            }
            next = nodes.next();
        }
        Self { letters, pieces }
    }

    /// The number of the letter behind this place in the page.
    fn number(&self, cx: &JSContext, place: &RootedSelectionBoundary) -> Option<usize> {
        let no_gc = cx.no_gc();
        let own = |piece: &&Piece| {
            matches!(piece.kind, Kind::Text) && piece.run.node == place.container
        };
        if let Some(piece) = self.pieces.iter().find(own) {
            let data = place.container.downcast::<CharacterData>()?.data();
            let mut units = 0;
            let is_before = |letter: &char| {
                units += letter.len_utf16() as u32;
                units <= place.offset
            };
            let letters = data.chars().take_while(is_before).count();
            return Some(piece.run.range.start + piece.shown(letters));
        }
        let is_before = |piece: &Piece| piece.start().cmp(no_gc, place) == Ordering::Less;
        let next = self.pieces.partition_point(is_before);
        let before = next.checked_sub(1).map(|it| &self.pieces[it]);
        let after = self.pieces.get(next);
        let is_inside =
            |piece: &&Piece| place.container.is_inclusive_ancestor_of(&piece.run.node);
        let after_it = after.filter(is_inside).map(|piece| piece.run.range.start);
        after_it
            .or(before.map(Piece::last))
            .or(after.map(|piece| piece.run.range.start))
    }

    fn piece_at(&self, number: usize) -> Option<&Piece> {
        let piece = self.pieces.partition_point(|piece| piece.last() < number);
        let piece = self.pieces.get(piece)?;
        (piece.run.range.start <= number).then_some(piece)
    }

    fn place(&self, number: usize, is_forward: bool) -> Option<RootedSelectionBoundary> {
        let piece = self.piece_at(number)?;
        Some(match piece.kind {
            Kind::Text => RootedSelectionBoundary {
                container: piece.run.node.clone(),
                offset: piece.written(number - piece.run.range.start, is_forward),
            },
            Kind::Thing => piece.beside((number - piece.run.range.start) as u32),
            Kind::LineBreak | Kind::Empty => piece.start(),
        })
    }

    /// The next place that the caret can be at, from this one on.
    fn from(&self, number: usize) -> Option<usize> {
        let piece = self.pieces.partition_point(|piece| piece.last() < number);
        let piece = self.pieces.get(piece)?;
        Some(piece.run.range.start.max(number))
    }

    /// The last place that the caret can be at, up to this one.
    fn up_to(&self, number: usize) -> Option<usize> {
        let piece = self
            .pieces
            .partition_point(|piece| piece.run.range.start <= number);
        let piece = self.pieces.get(piece.checked_sub(1)?)?;
        Some(piece.last().min(number))
    }

    fn step(&self, number: usize, direction: EditingDirection) -> Option<usize> {
        match direction {
            EditingDirection::Forward => self.from(number + 1),
            EditingDirection::Backward => self.up_to(number.checked_sub(1)?),
        }
    }

    /// Moves by letters or words, just as in a text field.
    fn by_letters(
        &self,
        number: usize,
        direction: EditingDirection,
        movement: RopeMovement,
    ) -> Option<usize> {
        let text: String = self.letters.iter().collect();
        let bytes = self.letters[..number].iter().map(|it| it.len_utf8()).sum::<usize>();
        let rope = Rope::new(text);
        let start = rope.utf8_offset_to_rope_index(Utf8CodeUnits(bytes as u32));
        let moved = |amount| {
            let end = rope.move_by(start, movement, amount);
            rope.index_to_character_offset(end).0 as usize
        };
        match direction {
            EditingDirection::Forward => self.from(moved(1).max(number + 1)),
            EditingDirection::Backward => self.up_to(moved(-1).min(number.checked_sub(1)?)),
        }
    }

    /// Where the caret is drawn: the area of the letter or thing behind it, without its width, or the
    /// end of the one before it.
    fn area(&self, cx: &mut JSContext, number: usize) -> Option<Area> {
        let piece = self.piece_at(number)?;
        let edge = |mut area: Area, at_end: bool| {
            if at_end {
                area.origin.x = area.max_x();
            }
            area.size.width = Au(0);
            area
        };
        match piece.kind {
            Kind::Text | Kind::Thing => {
                if number < piece.run.range.end &&
                    let Some(area) = self.letter(cx, number)
                {
                    return Some(edge(area, false));
                }
                // A space at the end of a wrapped line isn't drawn, either.
                let before = (number > piece.run.range.start).then(|| number - 1)?;
                Some(edge(self.letter(cx, before)?, true))
            },
            Kind::LineBreak | Kind::Empty => {
                let area = piece.run.node.border_box(cx).filter(|it| it.size.height > Au(0));
                let parent = || piece.run.node.GetParentNode()?.content_box(cx);
                Some(edge(area.or_else(parent)?, false))
            },
        }
    }

    /// Where a single letter or thing is drawn.
    fn letter(&self, cx: &mut JSContext, number: usize) -> Option<Area> {
        let piece = self.piece_at(number + 1)?;
        if piece.run.range.start > number {
            return None;
        }
        match piece.kind {
            Kind::Text => {
                let part = piece.run.part(&(number..number + 1));
                let (element, area) = place(&piece.run.node, &part)?;
                Some(in_page(cx, &element, area))
            },
            Kind::Thing => piece.run.node.border_box(cx),
            Kind::LineBreak | Kind::Empty => None,
        }
    }

    /// The last place in this direction that's on the same line, which has this area.
    fn edge_of_line(
        &self,
        cx: &mut JSContext,
        number: usize,
        line: &Area,
        direction: EditingDirection,
    ) -> usize {
        let is_new_line = |letter: &char| *letter == '\n';
        let (before, after) = self.letters.split_at(number);
        // Blocks can stand side by side.
        let (mut same, mut far) = match direction {
            EditingDirection::Forward => {
                let more = after.iter().position(is_new_line).unwrap_or(after.len());
                (number, self.up_to(number + more).unwrap_or(number))
            },
            EditingDirection::Backward => {
                let start = before.iter().rposition(is_new_line).map_or(0, |it| it + 1);
                (number, self.from(start).unwrap_or(number))
            },
        };
        // A line can have a million letters, so look at a few only.
        while same != far {
            let middle = match direction {
                EditingDirection::Forward => (same + far).div_ceil(2),
                EditingDirection::Backward => (same + far) / 2,
            };
            if self.area(cx, middle).is_some_and(|area| is_on(line, &area)) {
                same = middle;
            } else {
                far = match direction {
                    EditingDirection::Forward => middle - 1,
                    EditingDirection::Backward => middle + 1,
                };
            }
        }
        same
    }

    /// The place closest to `x` among these.
    fn closest(
        &self,
        cx: &mut JSContext,
        places: impl Iterator<Item = usize>,
        x: Au,
    ) -> Option<usize> {
        let away = |it| Some(((self.area(cx, it)?.origin.x - x).abs(), it));
        let closest = places.filter_map(away).min_by_key(|(away, _)| *away);
        closest.map(|(_, at)| at)
    }

    /// The place behind a line that's on it up to `end`. If the line is wrapped, this place is drawn at
    /// the start of the next one.
    fn behind_line(&self, cx: &mut JSContext, end: usize, line: &Area) -> usize {
        let is_wrapped = self.letters.get(end).is_some_and(|letter| !letter.is_whitespace()) &&
            self.letter(cx, end).is_some_and(|area| is_on(line, &area));
        end + usize::from(is_wrapped)
    }

    /// Moves by lines: at least as far as `distance`, and as close to `x` as possible. After the last
    /// line, to the end of the text.
    fn by_lines(
        &self,
        cx: &mut JSContext,
        number: usize,
        direction: EditingDirection,
        distance: Au,
        x: Au,
    ) -> Option<usize> {
        let from = middle(&self.area(cx, number)?);
        let is_forward = direction == EditingDirection::Forward;
        let mut at = number;
        let line = loop {
            if let Some(area) = self.area(cx, at) {
                let is_there = match is_forward {
                    true => area.min_y() >= from + distance,
                    false => area.max_y() <= from - distance,
                };
                if is_there {
                    break area;
                }
                at = self.edge_of_line(cx, at, &area, direction);
            }
            let Some(next) = self.step(at, direction) else {
                return Some(at);
            };
            at = next;
        };
        let edge = self.edge_of_line(cx, at, &line, direction);
        let (start, end) = (at.min(edge), at.max(edge));
        if x == LINE_END {
            return Some(self.behind_line(cx, end, &line));
        }
        // First a few places of a long line, then those around the best one.
        let stride = (end - start) / 500 + 1;
        let best = self.closest(cx, (start..=end).step_by(stride), x)?;
        let around = best.saturating_sub(stride).max(start)..=(best + stride).min(end);
        let best = self.closest(cx, around, x)?;
        // Letters can belong together, such as those of a flag.
        let grapheme = |from, direction| self.by_letters(from, direction, RopeMovement::Grapheme);
        let before = grapheme(best, EditingDirection::Backward).filter(|it| *it >= start);
        let after = before.and_then(|it| grapheme(it, EditingDirection::Forward));
        Some(if after > Some(best) { before? } else { best })
    }

    fn to_line_end(
        &self,
        cx: &mut JSContext,
        number: usize,
        direction: EditingDirection,
    ) -> Option<usize> {
        let line = self.area(cx, number)?;
        let end = self.edge_of_line(cx, number, &line, direction);
        Some(match direction {
            EditingDirection::Forward => self.behind_line(cx, end, &line),
            EditingDirection::Backward => end,
        })
    }
}

fn middle(area: &Area) -> Au {
    area.origin.y + area.size.height / 2
}

fn is_on(line: &Area, area: &Area) -> bool {
    middle(area) >= line.min_y() && middle(area) <= line.max_y()
}

/// Where the caret comes to from here. `x` is where it was before it moved by lines, and stays the
/// same while it does.
pub(crate) fn moved(
    cx: &mut JSContext,
    root: &Node,
    from: &RootedSelectionBoundary,
    direction: EditingDirection,
    motion: EditingMotion,
    x: &mut Option<Au>,
) -> Option<RootedSelectionBoundary> {
    let text = Text::of(cx, root);
    let number = text.number(cx, from)?;
    let wanted = x.take();
    // Behind a line, which the letter before it is on.
    let is_behind = wanted == Some(LINE_END) &&
        number.checked_sub(1).is_some_and(|it| text.letters.get(it) != Some(&'\n'));
    let on_line = number - usize::from(is_behind);
    let to = match motion {
        EditingMotion::Character => text.by_letters(number, direction, RopeMovement::Character),
        EditingMotion::Grapheme => text.by_letters(number, direction, RopeMovement::Grapheme),
        EditingMotion::Word => text.by_letters(number, direction, RopeMovement::Word),
        EditingMotion::Line | EditingMotion::Page => {
            let wanted = match wanted {
                Some(wanted) => wanted,
                None => text.area(cx, number)?.origin.x,
            };
            *x = Some(wanted);
            let window = root.owner_window();
            let shown = root.border_box(cx)?.size.height;
            let shown = shown.min(Au::from_px(window.InnerHeight()));
            let distance = match motion {
                EditingMotion::Page => shown * 3 / 4,
                _ => Au(0),
            };
            text.by_lines(cx, on_line, direction, distance, wanted)
        },
        EditingMotion::LineStartOrEnd => {
            *x = (direction == EditingDirection::Forward).then_some(LINE_END);
            text.to_line_end(cx, on_line, direction)
        },
        EditingMotion::DocumentStartOrEnd => match direction {
            EditingDirection::Forward => text.up_to(text.letters.len()),
            EditingDirection::Backward => text.from(0),
        },
    };
    text.place(to.unwrap_or(number), direction == EditingDirection::Forward)
}

/// The place in the text that belongs to this one, which may be between two elements.
pub(crate) fn place_in_text(
    cx: &mut JSContext,
    root: &Node,
    place: RootedSelectionBoundary,
) -> RootedSelectionBoundary {
    let text = Text::of(cx, root);
    let number = text.number(cx, &place);
    number.and_then(|it| text.place(it, false)).unwrap_or(place)
}

/// Scrolls so that the caret can be seen.
pub(crate) fn show_caret(cx: &mut JSContext, root: &Node, caret: &RootedSelectionBoundary) {
    let text = Text::of(cx, root);
    let Some(number) = text.number(cx, caret) else {
        return;
    };
    let element = text.piece_at(number).and_then(|piece| {
        let mut around = piece.run.node.inclusive_ancestors(ShadowIncluding::No);
        around.find_map(DomRoot::downcast::<Element>)
    });
    if let Some(element) = element &&
        let Some(area) = text.area(cx, number)
    {
        scroll_to(cx, &element, area, ScrollLogicalPosition::Nearest);
    }
}

/// The first and the last place for the caret in this element.
pub(crate) fn ends_of(
    cx: &mut JSContext,
    root: &Node,
) -> (RootedSelectionBoundary, RootedSelectionBoundary) {
    let text = Text::of(cx, root);
    let place = |number: Option<usize>| {
        let place = number.and_then(|number| text.place(number, false));
        place.unwrap_or_else(|| RootedSelectionBoundary::start_of(root))
    };
    (place(text.from(0)), place(text.up_to(text.letters.len())))
}

/// The text between two places, as it goes to the clipboard: blocks begin on a new line, and the cells
/// of a table have tabs between them, as spreadsheets expect it.
pub(crate) fn text_between(
    cx: &mut JSContext,
    start: &RootedSelectionBoundary,
    end: &RootedSelectionBoundary,
) -> Option<String> {
    let mut around = start.container.inclusive_ancestors(ShadowIncluding::Yes);
    let root = around.find(|it| it.is_shadow_including_inclusive_ancestor_of(&end.container))?;
    let text = Text::new(cx, &root, true);
    let range = text.number(cx, start)?..text.number(cx, end)?;
    let mut cache = Default::default();
    let mut copied = String::new();
    let mut last: Option<&Piece> = None;
    for piece in &text.pieces {
        let part = piece.run.range.start.max(range.start)..piece.run.range.end.min(range.end);
        if piece.run.range.start > range.end || piece.last() < range.start {
            continue;
        }
        if piece.run.node.used_user_select(cx.no_gc(), &mut cache) == UsedUserSelect::None {
            continue;
        }
        if let Some(last) = last &&
            text.letters[last.run.range.end..piece.run.range.start].contains(&'\n')
        {
            // A line break at the end of a block doesn't begin another line.
            if matches!(last.kind, Kind::LineBreak) && copied.ends_with('\n') {
                copied.pop();
            }
            copied.push_str(between(&last.run.node, &piece.run.node));
        }
        if matches!(piece.kind, Kind::Text | Kind::LineBreak) && !part.is_empty() {
            let letters = &text.letters[part];
            // A space that doesn't break is only there to keep the other ones.
            copied.extend(letters.iter().map(|it| if *it == '\u{A0}' { ' ' } else { *it }));
        }
        last = Some(piece);
    }
    Some(copied)
}

/// What's between the texts of two blocks.
fn between(before: &Node, after: &Node) -> &'static str {
    let around = |node: &Node, is_it: fn(&Node) -> bool| {
        let mut around = node.inclusive_ancestors(ShadowIncluding::No);
        around.find(|it| is_it(it))
    };
    let is_cell = |node: &Node| node.is::<HTMLTableCellElement>();
    let cells = around(before, is_cell).zip(around(after, is_cell));
    if cells.is_some_and(|(one, other)| one != other && one.GetParentNode() == other.GetParentNode())
    {
        return "\t";
    }
    let is_paragraph = |node: &Node| node.is::<HTMLParagraphElement>();
    let (one, other) = (around(before, is_paragraph), around(after, is_paragraph));
    if one != other { "\n\n" } else { "\n" }
}
