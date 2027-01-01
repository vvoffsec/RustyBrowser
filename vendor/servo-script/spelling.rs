/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Looks for wrong words where the person writes, and tells the layout where to mark them. All of it
//! happens in the page's process, and the page doesn't learn about it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use euclid::Point2D;
use html5ever::local_name;
use js::context::{JSContext, NoGC};
use layout_api::QueryMsg;
use rustc_hash::FxHasher;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::SelectionBinding::SelectionMethods;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::PipelineId;
use servo_base::text::{RangeAny, Utf16CodeUnits};
use servo_constellation_traits::ScriptToConstellationMessage;
use servo_constellation_traits::spelling::WrongWord;
use spellbook::Dictionary;
use style_traits::CSSPixel;

use self::words::{shown_before, words_in, written_place};
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::execcommand::execcommands::DocumentExecCommandSupport;
use crate::dom::html::form_controls::input_type::InputType;
use crate::dom::html::form_controls::text_control::TextControlElement;
use crate::dom::html::form_controls::text_input::InputEventType;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::types::{HTMLInputElement, HTMLTextAreaElement};
use crate::event_loop::script_thread::ScriptThread;
use crate::finding::{Mark, Marks, Part, Run, in_page, place, runs_of, shown_text};

mod words;

/// In letters. Looking at more would take long for each key that the person presses.
const LONGEST_TEXT: usize = 50_000;
const MOST_MARKS: usize = 1000;

/// From this many words on, a text with mostly wrong ones is in another language.
const ENOUGH_WORDS: usize = 8;

static ENGLISH: LazyLock<Option<Dictionary>> = LazyLock::new(|| {
    let rules = include_str!("spelling/en.aff");
    Dictionary::new(rules, include_str!("spelling/en.dic")).ok()
});

static WRONG: Mutex<BTreeMap<PipelineId, Arc<Marks>>> = Mutex::new(BTreeMap::new());

pub fn wrong_in(page: PipelineId) -> Option<Arc<Marks>> {
    let wrong = WRONG.lock().unwrap_or_else(PoisonError::into_inner);
    wrong.get(&page).cloned()
}

pub fn forget(page: PipelineId) {
    let mut wrong = WRONG.lock().unwrap_or_else(PoisonError::into_inner);
    wrong.remove(&page);
}

/// Where the person writes.
enum Caret {
    /// In letters.
    Control(usize),
    /// In this text node, in UTF-16.
    Host(usize, usize),
}

/// What the person has opened the menu on.
struct Chosen {
    word: WrongWord,
    start: (usize, u32),
}

#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Spelling {
    /// Where the person writes, or wrote last.
    field: MutNullableDom<Element>,
    /// Whether the browser process sends their own words.
    hears_of_words: Cell<bool>,
    /// Nothing until they're here, or if the person doesn't want any checks.
    #[ignore_malloc_size_of = "Small"]
    own_words: RefCell<Option<Rc<BTreeSet<String>>>>,
    /// Whether the person has done something since the last look. Otherwise, a page could find out
    /// their own words by the time that it takes to check what it writes itself.
    is_due: Cell<bool>,
    /// The version of the field at the last look, and a number for its text.
    seen: Cell<(u64, u64)>,
    #[no_trace]
    #[ignore_malloc_size_of = "Small"]
    chosen: RefCell<Option<Chosen>>,
}

/// A word that may be wrong.
struct Wrong {
    word: String,
    parts: Vec<(DomRoot<Node>, Part)>,
}

impl Wrong {
    fn start(&self) -> (usize, u32) {
        let (node, part) = &self.parts[0];
        (node.to_opaque().0, part.start.0)
    }
}

impl Spelling {
    pub(crate) fn person_did_something(&self) {
        self.is_due.set(true);
    }
}

fn is_english(word: &str) -> bool {
    ENGLISH.as_ref().is_none_or(|english| english.check(word))
}

/// Changes with the text of a field. That of an editing host also does with its attributes.
fn version(field: &Element) -> u64 {
    match as_control(field) {
        Some(control) => control.text_input().version(),
        None => field.upcast::<Node>().inclusive_descendants_version(),
    }
}

/// Only changes with the text of a field and the nodes that it's in, which the marks belong to.
fn number_of_text(no_gc: &NoGC, field: &Element) -> u64 {
    if as_control(field).is_some() {
        return version(field);
    }
    let mut number = FxHasher::default();
    let nodes = field.upcast::<Node>();
    for node in nodes.traverse_preorder_unrooted(no_gc, ShadowIncluding::No) {
        if let Some(text) = node.downcast::<CharacterData>() {
            (node.to_opaque().0, &*text.data()).hash(&mut number);
        }
    }
    number.finish()
}

/// The field around this element, if its text can be checked.
fn field_of(element: &Element) -> Option<DomRoot<Element>> {
    if element.is::<HTMLTextAreaElement>() {
        return Some(DomRoot::from_ref(element));
    }
    if let Some(input) = element.downcast::<HTMLInputElement>() {
        let has_words = matches!(*input.input_type(), InputType::Text(_) | InputType::Search(_));
        return has_words.then(|| DomRoot::from_ref(element));
    }
    DomRoot::downcast(element.upcast::<Node>().editing_host_of()?)
}

fn as_control(field: &Element) -> Option<&dyn TextControlElement> {
    if let Some(input) = field.downcast::<HTMLInputElement>() {
        return Some(input);
    }
    Some(field.downcast::<HTMLTextAreaElement>()?)
}

/// <https://html.spec.whatwg.org/multipage/#dom-spellcheck>
pub(crate) fn wants_checks(element: &Element) -> bool {
    let wish = element
        .upcast::<Node>()
        .inclusive_ancestors(ShadowIncluding::Yes)
        .filter_map(DomRoot::downcast::<Element>)
        .find_map(|element| {
            let wish = element.get_attribute_string_value(&local_name!("spellcheck"))?;
            match &*wish.to_ascii_lowercase() {
                "" | "true" => Some(true),
                "false" => Some(false),
                _ => None,
            }
        });
    wish.unwrap_or(true)
}

impl Document {
    /// Marks the wrong words in the field where the person writes. Has to be called before the page is
    /// drawn, so that the marks fit to what they have just typed.
    pub(crate) fn check_spelling(&self, cx: &mut JSContext) {
        let spelling = self.spelling();
        let is_due = spelling.is_due.take();
        if is_due &&
            let Some(field) = self.focus_handler().focused_area().element().and_then(field_of)
        {
            spelling.field.set(Some(&field));
            if !spelling.hears_of_words.replace(true) {
                self.ask_for_own_words();
            }
        }
        let Some(field) = spelling.field.get() else {
            return;
        };
        let last = spelling.seen.get();
        let version = version(&field);
        if !is_due && last.0 == version {
            return;
        }
        let text = number_of_text(cx.no_gc(), &field);
        spelling.seen.set((version, text));
        let mut marks = Marks::default();
        if is_due {
            let caret = self.caret_in(cx, &field);
            for wrong in self.wrong_words(cx, &field, caret) {
                for (node, part) in wrong.parts {
                    let is_current = false;
                    marks.add(node.to_opaque(), Mark { part, is_current });
                }
            }
        } else if last.1 == text {
            return;
        }
        // Otherwise the page has changed the text itself, so the marks may not fit it anymore.
        let window = self.window();
        let mut all = WRONG.lock().unwrap_or_else(PoisonError::into_inner);
        let page = window.pipeline_id();
        all.insert(page, Arc::new(marks));
        // Also if nothing is new. Otherwise, a page could find out the person's own words by the time
        // that this takes.
        window.layout().set_needs_new_display_list();
    }

    /// The answer comes again each time that the person changes something in the settings.
    fn ask_for_own_words(&self) {
        let global = self.window().as_global_scope();
        let task_source = (global.task_manager())
            .user_interaction_task_source()
            .to_sendable();
        let page = self.window().pipeline_id();
        let answer = GenericCallback::new(move |words: Result<Option<BTreeSet<String>>, _>| {
            let words = words.ok().flatten();
            task_source.queue(task!(keep_own_words: move || {
                let Some(this) = ScriptThread::find_document(page) else {
                    return;
                };
                let spelling = this.spelling();
                spelling.own_words.replace(words.map(Rc::new));
                spelling.person_did_something();
                this.window().layout().set_needs_new_display_list();
            }));
        });
        if let Ok(answer) = answer {
            let message = ScriptToConstellationMessage::GetOwnWords(answer);
            let _ = global.script_to_constellation_chan().send(message);
        }
    }

    /// Nothing if the person is somewhere else, or has selected something.
    fn caret_in(&self, cx: &mut JSContext, field: &Element) -> Option<Caret> {
        if !field.focus_state() {
            return None;
        }
        if let Some(control) = as_control(field) {
            let caret = control.text_input().caret();
            return caret.map(|at| Caret::Control(at.0 as usize));
        }
        let selection = self.selection().filter(|it| it.collapsed())?;
        let mut node = selection.GetFocusNode(cx)?;
        let mut offset = selection.FocusOffset(cx) as usize;
        if !node.is::<CharacterData>() {
            // It's behind the text that ends there.
            node = node.children().nth(offset.checked_sub(1)?)?;
            while let Some(last) = node.GetLastChild() {
                node = last;
            }
            offset = node.is::<CharacterData>().then(|| node.len())? as usize;
        }
        Some(Caret::Host(node.to_opaque().0, offset))
    }

    /// The wrong words in this field, except for the one that the person is writing.
    fn wrong_words(
        &self,
        cx: &mut JSContext,
        field: &Element,
        caret: Option<Caret>,
    ) -> Vec<Wrong> {
        let own_words = self.spelling().own_words.borrow().clone();
        let Some(own_words) = own_words.filter(|_| field.is_connected() && wants_checks(field))
        else {
            return Vec::new();
        };
        // An empty one shows a hint.
        if as_control(field).is_some_and(|control| {
            control.is_read_only_or_disabled() || control.text_input().is_empty()
        }) {
            return Vec::new();
        }
        self.window().layout_reflow(cx, QueryMsg::BoxAreas);
        let (text, runs) = shown_text(field.upcast(), cx.no_gc(), LONGEST_TEXT);
        if text.len() > LONGEST_TEXT {
            return Vec::new();
        }
        let writes_at = caret.and_then(|caret| match caret {
            Caret::Control(at) => Some(runs.first()?.range.start + at),
            Caret::Host(node, at) => {
                let run = runs.iter().find(|run| run.node.to_opaque().0 == node)?;
                let written = run.node.downcast::<CharacterData>()?.data();
                let shown = text[run.range.clone()].iter().copied();
                Some(run.range.start + shown_before(&written, shown, at)?)
            },
        });
        let is_host = as_control(field).is_none();
        let unchecked: Vec<Run<()>> = runs
            .iter()
            .filter(|run| {
                let element = run.node.GetParentElement();
                is_host &&
                    !(run.node.is_editable_or_editing_host() &&
                        element.is_some_and(|element| wants_checks(&element)))
            })
            .map(|run| Run {
                range: run.range.clone(),
                node: (),
            })
            .collect();
        let mut words = words_in(&text);
        words.retain(|word| runs_of(&unchecked, word).next().is_none());
        let count = words.len();
        // By the dictionary alone: that a text has no marks must say nothing about their own words.
        let mut foreign = 0;
        let mut known = HashMap::new();
        let wrong: Vec<(String, Range<usize>)> = words
            .into_iter()
            .filter(|word| word.len() <= WrongWord::LONGEST)
            .map(|word| (text[word.clone()].iter().collect::<String>(), word))
            .filter(|(word, _)| {
                // Each one only once. Repeated words would make the time easier to measure.
                let (is_english, is_right) = known.get(word).copied().unwrap_or_else(|| {
                    let is_english = is_english(word);
                    let is_own = own_words.contains(word) || own_words.contains(&word.to_lowercase());
                    let found = (is_english, is_english || is_own);
                    known.insert(word.clone(), found);
                    found
                });
                foreign += usize::from(!is_english);
                !is_right
            })
            .collect();
        if count >= ENOUGH_WORDS && foreign * 2 > count {
            return Vec::new();
        }
        wrong
            .into_iter()
            .filter(|(_, place)| Some(place.end) != writes_at)
            .take(MOST_MARKS)
            .map(|(word, place)| {
                let parts = runs_of(&runs, &place);
                let parts = parts.map(|run| (run.node.as_rooted(), run.part(&place)));
                Wrong {
                    word,
                    parts: parts.collect(),
                }
            })
            .collect()
    }

    /// The wrong word at this point of the view, and a way for what the person wants to do with it.
    pub(crate) fn wrong_word_at(
        &self,
        cx: &mut JSContext,
        point: Point2D<f32, CSSPixel>,
    ) -> Option<(WrongWord, GenericCallback<usize>)> {
        let spelling = self.spelling();
        spelling.chosen.take();
        // Only where there are marks.
        wrong_in(self.window().pipeline_id()).filter(|marks| !marks.is_empty())?;
        let field = spelling.field.get()?;
        let caret = self.caret_in(cx, &field);
        let point = point.map(app_units::Au::from_f32_px);
        let wrong = self.wrong_words(cx, &field, caret).into_iter().find(|wrong| {
            wrong.parts.iter().any(|(node, part)| {
                let place = place(node, part).map(|(element, place)| in_page(cx, &element, place));
                place.is_some_and(|place| place.contains(point))
            })
        })?;
        let mut suggestions = Vec::new();
        if let Some(english) = &*ENGLISH {
            english.suggest(&wrong.word, &mut suggestions);
        }
        suggestions.truncate(WrongWord::MOST_SUGGESTIONS);
        let start = wrong.start();
        let word = WrongWord {
            word: wrong.word,
            suggestions,
        };

        let global = self.owner_global();
        let task_source = (global.task_manager())
            .user_interaction_task_source()
            .to_sendable();
        let page = self.window().pipeline_id();
        let answer = GenericCallback::new(move |number| {
            let Ok(number) = number else {
                return;
            };
            task_source.queue(task!(correct_word: move |cx| {
                if let Some(this) = ScriptThread::find_document(page) {
                    this.correct_word(cx, number);
                }
            }));
        });
        let answer = answer.ok()?;
        spelling.chosen.replace(Some(Chosen {
            word: word.clone(),
            start,
        }));
        Some((word, answer))
    }

    /// Puts this suggestion in the place of the word that the menu was opened on.
    fn correct_word(&self, cx: &mut JSContext, number: usize) {
        let spelling = self.spelling();
        spelling.person_did_something();
        let (Some(chosen), Some(field)) = (spelling.chosen.take(), spelling.field.get()) else {
            return;
        };
        // The page may have changed since.
        let is_it = |wrong: &Wrong| wrong.word == chosen.word.word && wrong.start() == chosen.start;
        let wrong = self.wrong_words(cx, &field, None).into_iter().find(is_it);
        let (Some(wrong), Some(new)) = (wrong, chosen.word.suggestions.get(number)) else {
            return;
        };
        let written = |node: &Node, at: usize| {
            let text = node.downcast::<CharacterData>()?;
            let shown = text.rendered_text(RangeAny::new(None, None))?;
            written_place(&text.data(), &shown, at)
        };
        let (Some((first, start)), Some((last, end))) = (wrong.parts.first(), wrong.parts.last())
        else {
            return;
        };
        let (Some(start), Some(end)) = (
            written(first, start.start.0 as usize),
            written(last, end.end.0 as usize),
        ) else {
            return;
        };

        if let Some(control) = as_control(&field) {
            let (start, end) = (Utf16CodeUnits(start), Utf16CodeUnits(end));
            control.set_range(Some(start), Some(end), None, None);
            let kind = InputEventType::InsertReplacementText;
            if !control.fire_beforeinput_event(cx, Some(new), kind) {
                control.insert_content(cx, new);
                control.queue_input_event(Some(new.clone()), kind);
            }
        } else if let Some(selection) = self.GetSelection(cx) &&
            selection.SetBaseAndExtent(cx, first, start, last, end).is_ok()
        {
            self.exec_command_for_command_id(cx, "insertText".into(), new.as_str().into());
        }
    }
}
