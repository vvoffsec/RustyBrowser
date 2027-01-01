/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Which pages look like on paper at the moment, so that the layout uses the styles for that, and the
//! text that it has put there.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use euclid::{Size2D, Vector2D};
use servo_base::id::PipelineId;
use servo_constellation_traits::PrintedWord;
use style_traits::CSSPixel;
use webrender_api::units::{LayoutPixel, LayoutPoint, LayoutRect, LayoutVector2D};

/// All text of a page, also far below the view.
#[derive(Default)]
pub struct Text {
    pub words: Vec<Word>,
    /// Where the page began in the view at that time.
    pub start: LayoutPoint,
}

pub struct Word {
    /// With the spaces after it. Text from right to left begins with its last letter, as in a PDF.
    pub text: String,
    /// In the view.
    pub place: LayoutRect,
    /// It doesn't scroll with the page.
    pub is_fixed: bool,
}

static PRINTING: Mutex<BTreeMap<PipelineId, Text>> = Mutex::new(BTreeMap::new());

fn printing() -> MutexGuard<'static, BTreeMap<PipelineId, Text>> {
    PRINTING.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn is_printing(page: PipelineId) -> bool {
    printing().contains_key(&page)
}

pub(crate) fn set_printing(page: PipelineId, is_printing: bool) {
    if is_printing {
        printing().entry(page).or_default();
    } else {
        printing().remove(&page);
    }
}

/// The layout calls this with what it has drawn.
pub fn set_text(page: PipelineId, text: Text) {
    if let Some(last) = printing().get_mut(&page) {
        *last = text;
    }
}

/// The page isn't drawn again when it only scrolls.
pub(crate) fn words_in_view(
    page: PipelineId,
    scrolled: Vector2D<f32, LayoutPixel>,
    view: Size2D<f32, CSSPixel>,
) -> Vec<PrintedWord> {
    let printing = printing();
    let Some(text) = printing.get(&page) else {
        return Vec::new();
    };
    let view = LayoutRect::from_size(view.cast_unit());
    let moved = -scrolled - text.start.to_vector();
    let place = |word: &Word| {
        let moved = if word.is_fixed {
            LayoutVector2D::zero()
        } else {
            moved
        };
        word.place.translate(moved)
    };
    { text.words.iter() }
        .map(|word| (word, place(word)))
        .filter(|(_, place)| view.intersects(place))
        .map(|(word, LayoutRect { min, max })| (word.text.clone(), [min.x, min.y, max.x, max.y]))
        .collect()
}
