//! Writing in text fields with an input method, and taking it back.

use embedder_traits::EditingAction;
use script::test::text_input::{ClipboardProvider, Lines, TextInput};
use servo_base::RopeMovement;
use servo_base::text::Utf16CodeUnits;

struct NoClipboard;

impl ClipboardProvider for NoClipboard {
    fn get_text(&mut self) -> Result<String, String> {
        Err("there's none".into())
    }

    fn set_text(&mut self, _: String) {}
}

fn field(text: &str) -> TextInput<NoClipboard> {
    let mut field = TextInput::new(Lines::Single, "".into(), NoClipboard);
    write(&mut field, text);
    field
}

fn write(field: &mut TextInput<NoClipboard>, text: &str) {
    for letter in text.chars() {
        field.perform_editing_action(EditingAction::InsertText(letter.into()));
    }
}

fn compose(field: &mut TextInput<NoClipboard>, previews: &[&str]) {
    for preview in previews {
        let text = preview.to_string();
        field.perform_editing_action(EditingAction::InsertCompositionText(text));
    }
    let last = previews.last().unwrap().to_string();
    field.perform_editing_action(EditingAction::EndComposition(last));
}

#[track_caller]
fn takes_back(field: &mut TextInput<NoClipboard>, steps: &[&str]) {
    let all: Vec<String> = std::iter::once(field.get_content().to_string())
        .chain(steps.iter().map(|step| step.to_string()))
        .collect();
    for text in &all[1..] {
        assert!(field.undo(false));
        assert_eq!(field.get_content().to_string(), *text);
    }
    assert!(!field.undo(false));
    for text in all.iter().rev().skip(1) {
        assert!(field.undo(true));
        assert_eq!(field.get_content().to_string(), *text);
    }
    assert!(!field.undo(true));
}

#[test]
fn a_composed_word_is_one_step() {
    let mut field = field("a");
    compose(&mut field, &["k", "か", "かn", "かな", "仮名"]);
    assert_eq!(field.get_content().to_string(), "a仮名");
    takes_back(&mut field, &["a", ""]);
}

#[test]
fn two_composed_words_are_two_steps() {
    let mut field = field("");
    compose(&mut field, &["k", "か"]);
    compose(&mut field, &["n", "な"]);
    takes_back(&mut field, &["か", ""]);
}

#[test]
fn empty_previews_leave_other_steps_alone() {
    let mut field = field("a");
    compose(&mut field, &["", "k", "", "か"]);
    takes_back(&mut field, &["a", ""]);
}

#[test]
fn a_word_that_was_given_up_is_no_step() {
    let mut field = field("a");
    compose(&mut field, &["k", "か", ""]);
    takes_back(&mut field, &[""]);
}

#[test]
fn a_composed_word_gives_back_what_was_selected() {
    let mut field = field("a");
    field.select_all();
    compose(&mut field, &["k", "か"]);
    takes_back(&mut field, &["a", ""]);
}

#[test]
fn a_word_that_is_too_long_takes_nothing_else_along() {
    let mut field = field("abcd");
    field.set_max_length(Some(Utf16CodeUnits(5)));
    field.modify_edit_point(-2, RopeMovement::Character);
    compose(&mut field, &["xyz", "uvw"]);
    assert_eq!(field.get_content().to_string(), "abucd");
}

#[test]
fn large_steps_are_forgotten() {
    let mut field = field("");
    for letter in ["a", "b", "c"] {
        field.perform_editing_action(EditingAction::InsertText(letter.repeat(9_000_000)));
    }
    let length = |field: &TextInput<NoClipboard>| field.get_content().to_string().len();
    for left in [18_000_000, 9_000_000] {
        assert!(field.undo(false));
        assert_eq!(length(&field), left);
    }
    assert!(!field.undo(false));
    // The last one always stays.
    field.perform_editing_action(EditingAction::InsertText("d".repeat(30_000_000)));
    assert!(field.undo(false));
    assert_eq!(length(&field), 9_000_000);
}
