/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What the fields for dates and times have in common. The browser process shows the calendar.

use servo_constellation_traits::{DateKind, DateRequest};

use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::event::Event;
use crate::dom::html::form_controls::input_type::InputType;

pub(crate) fn kind(input: &InputType) -> Option<DateKind> {
    match input {
        InputType::Date(_) => Some(DateKind::Date),
        InputType::DatetimeLocal(_) => Some(DateKind::DatetimeLocal),
        InputType::Month(_) => Some(DateKind::Month),
        InputType::Time(_) => Some(DateKind::Time),
        InputType::Week(_) => Some(DateKind::Week),
        _ => None,
    }
}

/// Whether it's one of the person that the page leaves to the browser.
pub(crate) fn is_click(event: &Event) -> bool {
    event.IsTrusted() && !event.DefaultPrevented() && *event.Type().str() == *"click"
}

/// How to write one, for somebody who types it.
pub(crate) fn hint(kind: DateKind) -> &'static str {
    match kind {
        DateKind::Date => "yyyy-mm-dd",
        DateKind::DatetimeLocal => "yyyy-mm-ddThh:mm",
        DateKind::Month => "yyyy-mm",
        DateKind::Time => "hh:mm",
        DateKind::Week => "yyyy-Www",
    }
}

/// The browser process ends pages that send more. The calendar has no such years anyway.
pub(crate) fn short(date: String) -> String {
    if date.len() <= DateRequest::LONGEST {
        date
    } else {
        String::new()
    }
}
