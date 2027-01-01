/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Formatted text for the clipboard, and from it. Both are written anew as simple HTML: links, lists,
//! tables, pictures, headings, and letters that are bold and so on. Nothing else gets through, such as
//! scripts, forms, frames, colors or what's hidden.

use html5ever::ns;
use js::context::{JSContext, NoGC};
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use servo_url::ServoUrl;
use style::computed_values::visibility::T as Visibility;
use style::computed_values::white_space_collapse::T as WhiteSpaceCollapse;
use style::values::computed::font::FontStyle;
use style::values::specified::text::TextDecorationLine;

use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::iterators::{PrePostIteration, ShadowIncluding};
use crate::dom::node::{Node, NodeTraits};
use crate::dom::selection::UsedUserSelect;
use crate::dom::selection_range::RootedSelectionBoundary;
use crate::dom::servoparser::ServoParser;
use crate::dom::text::Text;

/// How many elements may be in each other. Reading them gets slower with each one, and the page that
/// they're pasted into could crash.
const DEEPEST: usize = 500;

/// What letters look like.
#[derive(Clone, Copy, Default, PartialEq)]
struct Look {
    is_bold: bool,
    is_italic: bool,
    is_underlined: bool,
    is_struck: bool,
    is_raised: bool,
    is_lowered: bool,
    is_code: bool,
}

impl Look {
    fn tags(self) -> impl DoubleEndedIterator<Item = &'static str> {
        [
            (self.is_bold, "b"),
            (self.is_italic, "i"),
            (self.is_underlined, "u"),
            (self.is_struck, "s"),
            (self.is_raised, "sup"),
            (self.is_lowered, "sub"),
            (self.is_code, "code"),
        ]
        .into_iter()
        .filter_map(|(is_it, tag)| is_it.then_some(tag))
    }

    /// What the elements mean by themselves, in both directions.
    fn add_tag(&mut self, name: &str) {
        match name {
            "sup" => self.is_raised = true,
            "sub" => self.is_lowered = true,
            "code" | "kbd" | "samp" | "tt" => self.is_code = true,
            _ => {},
        }
    }
}

/// What an element does with the text in it.
#[derive(Clone, Copy, Default)]
struct Setting {
    look: Look,
    is_block: bool,
    /// Several spaces aren't shown as one.
    keeps_spaces: bool,
    /// New lines are shown, too.
    keeps_lines: bool,
    is_hidden: bool,
}

/// An element around the current node.
struct Open {
    setting: Setting,
    tag: Option<Tag>,
    /// Only what has something selected in it gets written.
    is_written: bool,
}

struct Tag {
    name: &'static str,
    attributes: String,
}

pub(crate) fn has_name(element: &Element, names: &[&str]) -> bool {
    names.iter().any(|name| **element.local_name() == **name)
}

/// What gets written for an element.
fn tag_for(element: &Element, is_block: bool) -> Option<&'static str> {
    const SAME: [&str; 21] = [
        "a", "blockquote", "caption", "h1", "h2", "h3", "h4", "h5", "h6", "li", "ol", "p", "pre",
        "table", "tbody", "td", "tfoot", "th", "thead", "tr", "ul",
    ];
    let same = SAME.iter().find(|name| **element.local_name() == ***name);
    same.copied().or(is_block.then_some("div"))
}

/// These have no text in them, or none that belongs to the one around them.
fn is_left_out(element: &Element) -> bool {
    const NAMES: [&str; 29] = [
        "annotation", "annotation-xml", "audio", "button", "canvas", "datalist", "dialog", "embed",
        "frame", "frameset", "head", "iframe", "input", "map", "meter", "noembed", "noframes",
        "noscript", "object", "option", "progress", "script", "select", "style", "template",
        "textarea", "title", "video", "xmp",
    ];
    // Of a formula, only the letters stay.
    !element.is::<HTMLElement>() && *element.namespace() != ns!(mathml) || has_name(element, &NAMES)
}

fn escape(text: &str, into: &mut String) {
    for letter in text.chars() {
        match letter {
            '&' => into.push_str("&amp;"),
            '<' => into.push_str("&lt;"),
            '>' => into.push_str("&gt;"),
            '"' => into.push_str("&quot;"),
            '\u{A0}' => into.push_str("&nbsp;"),
            _ => into.push(letter),
        }
    }
}

/// An address that leads somewhere from any other page, too.
fn address(element: &Element, name: &str, base: Option<&ServoUrl>) -> Option<ServoUrl> {
    let written = attribute(element, name)?;
    match base {
        Some(base) => base.join(written.trim()).ok(),
        None => ServoUrl::parse(written.trim()).ok(),
    }
}

fn attribute(element: &Element, name: &str) -> Option<String> {
    let attributes = element.attrs().borrow();
    let attribute = attributes.iter().find(|it| **it.local_name() == *name)?;
    Some((**attribute.value()).to_owned())
}

/// The attributes that are worth keeping. None if nothing is left of the element without them.
fn attributes_for(element: &Element, tag: &str, base: Option<&ServoUrl>) -> Option<String> {
    let mut kept = String::new();
    let mut add = |name: &str, value: &str| {
        kept.push_str(&format!(" {name}=\""));
        escape(value, &mut kept);
        kept.push('"');
    };
    match tag {
        "a" => {
            let to = address(element, "href", base)?;
            if !matches!(to.scheme(), "http" | "https" | "mailto" | "tel") {
                return None;
            }
            add("href", to.as_str());
        },
        "img" => {
            let from = address(element, "src", base)?;
            let is_picture = match from.scheme() {
                "http" | "https" => true,
                "data" => from.as_str().starts_with("data:image/"),
                _ => false,
            };
            if !is_picture {
                return None;
            }
            add("src", from.as_str());
            if let Some(text) = attribute(element, "alt") {
                add("alt", &text);
            }
        },
        _ => {},
    }
    let numbers: &[&str] = match tag {
        "img" => &["width", "height"],
        "td" | "th" => &["colspan", "rowspan"],
        "ol" => &["start"],
        _ => &[],
    };
    for name in numbers {
        if let Some(number) = attribute(element, name).and_then(|it| it.trim().parse::<u32>().ok()) {
            add(name, &number.to_string());
        }
    }
    Some(kept)
}

#[derive(Default)]
struct Writer {
    html: String,
    look: Look,
    /// Where the current line begins. White space at the start of it isn't shown.
    line: usize,
    open: Vec<Open>,
}

impl Writer {
    fn end_look(&mut self) {
        for tag in std::mem::take(&mut self.look).tags().rev() {
            self.html.push_str(&format!("</{tag}>"));
        }
    }

    fn end_line(&mut self) {
        self.end_look();
        if self.html[self.line..].trim().is_empty() {
            self.html.truncate(self.line);
        }
    }

    fn tag(&mut self, text: &str, is_block: bool) {
        if is_block {
            self.end_line();
        } else {
            self.end_look();
        }
        self.html.push_str(text);
        if is_block {
            self.line = self.html.len();
        }
    }

    /// Writes the elements around the current node that haven't been yet.
    fn write_open(&mut self) {
        for number in 0..self.open.len() {
            let open = &mut self.open[number];
            if std::mem::replace(&mut open.is_written, true) {
                continue;
            }
            if let Some(tag) = &open.tag {
                let (text, is_block) = (format!("<{}{}>", tag.name, tag.attributes), tag.name != "a");
                self.tag(&text, is_block);
            }
        }
    }

    fn close(&mut self) {
        let Some(open) = self.open.pop() else {
            return;
        };
        if let Some(tag) = open.tag.filter(|_| open.is_written) {
            self.tag(&format!("</{}>", tag.name), tag.name != "a");
        }
    }

    fn is_in(&self, names: &[&str]) -> bool {
        let mut tags = self.open.iter().filter_map(|open| open.tag.as_ref());
        tags.any(|tag| names.contains(&tag.name))
    }

    fn setting(&self) -> Setting {
        self.open.last().map(|open| open.setting).unwrap_or_default()
    }

    fn void(&mut self, tag: &str, attributes: &str) {
        self.write_open();
        self.tag(&format!("<{tag}{attributes}>"), tag != "img");
    }

    fn is_line_start(&self) -> bool {
        let mut new = self.open.iter().filter(|open| !open.is_written);
        self.html.len() == self.line || new.any(|open| open.setting.is_block)
    }

    fn write(&mut self, text: &str) {
        let setting = self.setting();
        let keeps_spaces = setting.keeps_spaces && !self.is_in(&["pre"]);
        if self.is_in(&["pre"]) && setting.keeps_lines {
            return self.write_letters(text, setting.look);
        }
        for (number, line) in text.split('\n').enumerate() {
            if number > 0 && setting.keeps_lines {
                self.void("br", "");
            }
            let mut shown = String::new();
            // The end of a line in the source is a space, too. A space that begins a line has to stay.
            let mut is_space = keeps_spaces && self.is_line_start();
            if number > 0 && !setting.keeps_lines {
                shown.push(' ');
                is_space = true;
            }
            for letter in line.chars() {
                let was_space = std::mem::replace(
                    &mut is_space,
                    matches!(letter, ' ' | '\t' | '\r' | '\u{C}'),
                );
                match letter {
                    '\t' if keeps_spaces => shown.push_str("\u{A0}\u{A0}\u{A0} "),
                    _ if !is_space => shown.push(letter),
                    _ if !was_space => shown.push(' '),
                    _ if keeps_spaces => shown.push('\u{A0}'),
                    _ => {},
                }
            }
            self.write_letters(&shown, setting.look);
        }
    }

    fn write_letters(&mut self, text: &str, mut look: Look) {
        let is_empty = text.trim_matches([' ', '\n', '\t', '\r']).is_empty();
        let is_start = self.line > 0 && self.html.len() == self.line;
        let is_collapsing = !self.is_in(&["pre"]);
        if text.is_empty() || is_empty && is_start && is_collapsing {
            return;
        }
        if is_empty && is_collapsing {
            // Around blocks it's nothing, so it may not write them.
            let is_block = |open: &Open| open.tag.as_ref().is_some_and(|tag| tag.name != "a");
            let mut new = self.open.iter().filter(|open| !open.is_written);
            if self.html.is_empty() || new.any(is_block) {
                return;
            }
        }
        self.write_open();
        // These look like that already.
        look.is_bold &= !self.is_in(&["h1", "h2", "h3", "h4", "h5", "h6", "th"]);
        look.is_underlined &= !self.is_in(&["a"]);
        look.is_code &= !self.is_in(&["pre"]);
        if look != self.look {
            self.end_look();
            for tag in look.tags() {
                self.html.push_str(&format!("<{tag}>"));
            }
            self.look = look;
        }
        if self.html.ends_with("<pre>") && text.starts_with('\n') {
            // The first one in there isn't shown.
            self.html.push('\n');
        }
        escape(text, &mut self.html);
    }

    fn finish(mut self) -> String {
        while !self.open.is_empty() {
            self.close();
        }
        self.end_look();
        self.html
    }
}

/// Which part of the nodes gets written.
struct Part<'a> {
    start: &'a RootedSelectionBoundary,
    end: &'a RootedSelectionBoundary,
    /// The nodes behind the two places. None at the end of what they're in.
    behind: [Option<DomRoot<Node>>; 2],
    is_in: bool,
}

impl<'a> Part<'a> {
    fn new(start: &'a RootedSelectionBoundary, end: &'a RootedSelectionBoundary) -> Self {
        Self {
            start,
            end,
            behind: [start, end].map(|it| it.container.children().nth(it.offset as usize)),
            is_in: false,
        }
    }

    /// Before `node`. Returns whether that's the end.
    fn enter(&mut self, node: &Node) -> bool {
        let [start, end] = &self.behind;
        self.is_in |= start.as_deref() == Some(node);
        end.as_deref() == Some(node)
    }

    /// Behind everything in `node`. Returns whether that's the end.
    fn leave(&mut self, node: &Node) -> bool {
        let [start, end] = &self.behind;
        self.is_in |= start.is_none() && *self.start.container == *node;
        end.is_none() && *self.end.container == *node
    }

    fn of_text(&mut self, node: &Node, text: &str) -> (String, bool) {
        let units: Vec<u16> = text.encode_utf16().collect();
        let (mut from, mut to) = (0, units.len());
        if *self.start.container == *node {
            self.is_in = true;
            from = (self.start.offset as usize).min(to);
        }
        let is_last = *self.end.container == *node;
        if is_last {
            to = (self.end.offset as usize).clamp(from, to);
        }
        let text = match self.is_in {
            true => String::from_utf16_lossy(&units[from..to]),
            false => String::new(),
        };
        (text, is_last)
    }
}

/// Writes what's in `root`, and `root` itself if that's wanted. Nothing if it's too deep.
fn write(
    no_gc: &NoGC,
    root: &Node,
    writes_root: bool,
    mut part: Option<Part>,
    base: Option<&ServoUrl>,
    setting_of: impl Fn(&Element, Setting) -> Setting,
) -> String {
    let mut writer = Writer::default();
    let mut selects = Default::default();
    let mut nodes = root.following_flat_tree_nodes_unrooted(no_gc);
    let mut next = nodes.next();
    while let Some(step) = next {
        match step {
            PrePostIteration::Enter(node) => {
                if **node != *root &&
                    let Some(part) = &mut part &&
                    part.enter(&node)
                {
                    break;
                }
                let is_in = part.as_ref().is_none_or(|part| part.is_in);
                let is_for_all = part.is_none() ||
                    node.used_user_select(no_gc, &mut selects) != UsedUserSelect::None;
                if let Some(element) = node.downcast::<Element>() {
                    let setting = setting_of(element, writer.setting());
                    let is_shown = !setting.is_hidden && (**node == *root || !is_left_out(element));
                    if is_in && is_shown && is_for_all {
                        if has_name(element, &["br", "hr"]) {
                            let name = if has_name(element, &["br"]) { "br" } else { "hr" };
                            writer.void(name, "");
                        } else if has_name(element, &["img"]) &&
                            let Some(attributes) = attributes_for(element, "img", base)
                        {
                            writer.void("img", &attributes);
                        }
                    }
                    let is_skipped = !is_shown || element.is_void();
                    let tag = tag_for(element, setting.is_block)
                        .filter(|_| !is_skipped && (**node != *root || writes_root))
                        .and_then(|name| {
                            let attributes = attributes_for(element, name, base)?;
                            Some(Tag { name, attributes })
                        });
                    if writer.open.len() == DEEPEST {
                        return String::new();
                    }
                    // Skipped ones are left, too.
                    writer.open.push(Open {
                        setting,
                        tag,
                        is_written: false,
                    });
                    if is_skipped {
                        // The selection can begin or end in there.
                        if let Some(part) = &mut part {
                            part.is_in |= node.is_inclusive_ancestor_of(&part.start.container);
                            if node.is_inclusive_ancestor_of(&part.end.container) {
                                break;
                            }
                        }
                        next = nodes.next_skipping_subtree();
                        continue;
                    }
                    // An empty cell keeps the others in their places.
                    if is_in && has_name(element, &["td", "th"]) {
                        writer.write_open();
                    }
                } else if node.is::<Text>() &&
                    let Some(data) = node.downcast::<CharacterData>()
                {
                    let (text, is_last) = match &mut part {
                        Some(part) => part.of_text(&node, &data.data()),
                        None => (data.data().clone(), false),
                    };
                    if is_for_all && !text.is_empty() {
                        writer.write(&text);
                    }
                    if is_last {
                        break;
                    }
                }
            },
            PrePostIteration::Leave(node) => {
                let is_end = part
                    .as_mut()
                    .is_some_and(|part| part.leave(&node));
                if node.is::<Element>() {
                    writer.close();
                }
                if is_end || **node == *root {
                    break;
                }
            },
        }
        next = nodes.next();
    }
    writer.finish()
}

/// How an element of the page is shown.
fn shown_setting(element: &Element, around: Setting) -> Setting {
    let Some(style) = element.style_without_reflow() else {
        return Setting {
            is_hidden: true,
            ..around
        };
    };
    let display = style.get_box().display;
    let (font, text) = (style.get_font(), style.get_inherited_text());
    let lines = style.get_text().text_decoration_line;
    let mut look = Look {
        is_bold: font.font_weight.value() >= 600.,
        is_italic: font.font_style != FontStyle::NORMAL,
        is_underlined: around.look.is_underlined || lines.contains(TextDecorationLine::UNDERLINE),
        is_struck: around.look.is_struck || lines.contains(TextDecorationLine::LINE_THROUGH),
        ..around.look
    };
    look.add_tag(element.local_name());
    let collapse = text.white_space_collapse;
    Setting {
        look,
        is_block: !display.is_line_participant() && !display.is_contents(),
        keeps_spaces: matches!(
            collapse,
            WhiteSpaceCollapse::Preserve | WhiteSpaceCollapse::BreakSpaces
        ),
        keeps_lines: collapse != WhiteSpaceCollapse::Collapse,
        is_hidden: display.is_none(),
    }
}

/// How an element from the clipboard would be shown, as far as that can be told without a layout.
fn written_setting(element: &Element, around: Setting) -> Setting {
    const BLOCKS: [&str; 37] = [
        "address", "article", "aside", "blockquote", "caption", "center", "dd", "details", "dir",
        "div", "dl", "dt", "fieldset", "figcaption", "figure", "footer", "form", "h1", "h2", "h3",
        "h4", "h5", "h6", "header", "hgroup", "legend", "li", "main", "menu", "nav", "ol", "p",
        "pre", "section", "summary", "table", "ul",
    ];
    let mut setting = Setting {
        is_block: has_name(element, &BLOCKS),
        is_hidden: attribute(element, "hidden").is_some(),
        ..around
    };
    let look = &mut setting.look;
    look.is_bold |= has_name(element, &["b", "strong"]);
    look.is_italic |= has_name(element, &["cite", "dfn", "em", "i", "var"]);
    look.is_underlined |= has_name(element, &["ins", "u"]);
    look.is_struck |= has_name(element, &["del", "s", "strike"]);
    look.add_tag(element.local_name());
    if has_name(element, &["pre"]) {
        (setting.keeps_spaces, setting.keeps_lines) = (true, true);
    }
    for declaration in attribute(element, "style").unwrap_or_default().split(';') {
        let Some((name, value)) = declaration.split_once(':') else {
            continue;
        };
        let value = value.split('!').next().unwrap_or_default();
        let value = value.trim().to_ascii_lowercase();
        match name.trim().to_ascii_lowercase().as_str() {
            "font-weight" => {
                let weight = value.parse().unwrap_or(0.);
                setting.look.is_bold = weight >= 600. || matches!(&*value, "bold" | "bolder");
            },
            "font-style" => setting.look.is_italic = value != "normal",
            "text-decoration" | "text-decoration-line" => {
                setting.look.is_underlined |= value.contains("underline");
                setting.look.is_struck |= value.contains("line-through");
            },
            "vertical-align" => {
                setting.look.is_raised = value == "super";
                setting.look.is_lowered = value == "sub";
            },
            "white-space" => {
                setting.keeps_spaces = matches!(&*value, "pre" | "pre-wrap" | "break-spaces");
                setting.keeps_lines = setting.keeps_spaces || value == "pre-line";
            },
            "display" => setting.is_hidden |= value == "none",
            "visibility" => setting.is_hidden |= value == "hidden",
            "mso-hide" => setting.is_hidden |= value == "all",
            _ => {},
        }
    }
    setting
}

/// What's between two places in the page. Blocks and lists that it's only a part of stay away.
pub(crate) fn html_between(
    cx: &mut JSContext,
    start: &RootedSelectionBoundary,
    end: &RootedSelectionBoundary,
) -> Option<String> {
    let mut around = start.container.inclusive_ancestors(ShadowIncluding::Yes);
    let common = around.find(|it| {
        it.is::<Element>() && it.is_shadow_including_inclusive_ancestor_of(&end.container)
    })?;
    // So that the layout is up to date.
    common.content_box(cx);
    let named = |names: &[&str]| {
        let mut around = common.inclusive_ancestors(ShadowIncluding::No);
        around.find(|it| it.downcast::<Element>().is_some_and(|it| has_name(it, names)))
    };
    let is_named = |names: &[&str]| common.downcast().is_some_and(|it| has_name(it, names));
    let whole = if is_named(&["tbody", "tfoot", "thead", "tr"]) {
        named(&["table"])
    } else if is_named(&["ol", "table", "ul"]) {
        Some(common.clone())
    } else {
        named(&["a"])
    };
    let writes_root = whole.is_some();
    let root = whole.unwrap_or(common);
    let base = root.owner_doc().base_url();
    let part = Part::new(start, end);
    let html = write(cx.no_gc(), &root, writes_root, Some(part), Some(&base), |it, around| {
        let mut setting = shown_setting(it, around);
        if let Some(style) = it.style_without_reflow() {
            // Something in there can still be shown, but hardly ever is.
            setting.is_hidden |= style.get_inherited_box().visibility != Visibility::Visible;
        }
        setting
    });
    Some(html).filter(|html| !html.is_empty())
}

/// What's left of HTML from the clipboard, or nothing if it has nothing to show.
pub(crate) fn cleaned(cx: &mut JSContext, document: &Document, html: &str) -> Option<String> {
    const MARKS: (&str, &str) = ("<!--StartFragment-->", "<!--EndFragment-->");
    let html = html.split_once(MARKS.0).map_or(html, |(_, html)| html);
    let html = html.split_once(MARKS.1).map_or(html, |(html, _)| html);
    let html = html.trim_matches(['\r', '\n']);
    // Some programs have the mark behind the beginning of the table.
    let begins = |tag: &&str| {
        let start = html.trim_start().get(..tag.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(tag))
    };
    let is_in_table = ["<col", "<tbody", "<td", "<tfoot", "<th", "<tr"].iter().any(begins);
    let html = match is_in_table {
        true => &format!("<table>{html}"),
        false => html,
    };
    // In here no script runs, and nothing gets loaded.
    let document = document.appropriate_template_contents_owner_document(cx);
    let root = document.create_element(cx, "body");
    for node in ServoParser::parse_flat_html_fragment(cx, &root, html, DEEPEST)? {
        let _ = root.upcast::<Node>().AppendChild(cx, &node);
    }
    let html = write(cx.no_gc(), root.upcast(), false, None, None, written_setting);
    Some(html).filter(|html| !html.is_empty())
}

/// The nodes of cleaned HTML, which can be put into the page.
pub(crate) fn nodes_of(cx: &mut JSContext, around: &Element, html: &str) -> Vec<DomRoot<Node>> {
    ServoParser::parse_html_fragment(cx, around, DOMString::from(html), false).collect()
}
