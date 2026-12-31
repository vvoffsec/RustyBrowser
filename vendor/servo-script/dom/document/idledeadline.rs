/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::VecDeque;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::callback::{RootedCallback, TracedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_config::pref;
use time::Duration;

use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::IdleDeadlineBinding::{
    IdleDeadlineMethods, IdleRequestCallback, IdleRequestOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::document::Document;
use crate::dom::globalscope::GlobalScope;
use crate::dom::performance::performance::{ToDOMHighResTimeStamp, coarse};
use crate::dom::window::Window;
use crate::event_loop::script_thread::ScriptThread;
use crate::event_loop::timers::{OneshotTimerCallback, OneshotTimerHandle};

/// The longest that an idle period can be.
const PERIOD: Duration = Duration::milliseconds(50);

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct IdleCallback {
    handle: u32,
    callback: TracedCallback<IdleRequestCallback>,
    timeout: Option<OneshotTimerHandle>,
}

/// What a page wants to do when it has time. Each page has idle periods of its own, so that none can
/// tell from them what others do.
/// <https://w3c.github.io/requestidlecallback/#start-an-idle-period-algorithm>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct IdleCallbacks {
    /// In the order of their handles.
    list: DomRefCell<VecDeque<IdleCallback>>,
    last_handle: Cell<u32>,
    /// Callbacks with higher handles wait for the next period.
    last_in_period: Cell<u32>,
    #[no_trace]
    period_end: Cell<CrossProcessInstant>,
}

impl IdleCallbacks {
    pub(crate) fn new() -> Self {
        Self {
            list: Default::default(),
            last_handle: Default::default(),
            last_in_period: Default::default(),
            period_end: Cell::new(CrossProcessInstant::epoch()),
        }
    }

    /// <https://w3c.github.io/requestidlecallback/#the-requestidlecallback-method>
    pub(crate) fn request(
        &self,
        document: &Document,
        callback: &RootedCallback<IdleRequestCallback>,
        options: &IdleRequestOptions,
    ) -> u32 {
        let handle = self.last_handle.get() + 1;
        self.last_handle.set(handle);
        let timeout = options.timeout.filter(|timeout| *timeout > 0);
        let timeout = timeout.map(|timeout| {
            let timeout = u64::from(timeout).max(shortest_wait(document));
            document.window().as_global_scope().schedule_callback(
                OneshotTimerCallback::IdleCallbackTimeout(handle),
                std::time::Duration::from_millis(timeout),
            )
        });
        self.list.borrow_mut().push_back(IdleCallback {
            handle,
            callback: callback.to_traced(),
            timeout,
        });
        handle
    }

    /// <https://w3c.github.io/requestidlecallback/#the-cancelidlecallback-method>
    pub(crate) fn cancel(&self, document: &Document, handle: u32) {
        self.take(document, handle);
    }

    pub(crate) fn clear(&self) {
        self.list.borrow_mut().clear();
    }

    fn take(
        &self,
        document: &Document,
        handle: u32,
    ) -> Option<TracedCallback<IdleRequestCallback>> {
        let mut list = self.list.borrow_mut();
        let position = list.iter().position(|entry| entry.handle == handle)?;
        let entry = list.remove(position)?;
        if let Some(timeout) = entry.timeout {
            document
                .window()
                .as_global_scope()
                .unschedule_callback(timeout);
        }
        Some(entry.callback)
    }

    /// Since when or from when on the next callback may run. If this gives none, something else has
    /// to happen before.
    pub(crate) fn due(&self, document: &Document) -> Option<CrossProcessInstant> {
        let next = self.list.borrow().front()?.handle;
        if !document.is_fully_active() {
            return None;
        }
        let now = CrossProcessInstant::now();
        if document.expects_frames() && ScriptThread::next_frame().is_none_or(|frame| frame <= now)
        {
            return None;
        }
        let period_end = self.period_end.get();
        if next <= self.last_in_period.get() && now < period_end {
            return Some(period_end - PERIOD);
        }
        Some(period_end + Duration::milliseconds(shortest_wait(document) as i64))
    }

    /// Run the next callback, which has to be due.
    /// <https://w3c.github.io/requestidlecallback/#invoke-idle-callbacks-algorithm>
    pub(crate) fn run_next(&self, cx: &mut JSContext, document: &Document) {
        let now = CrossProcessInstant::now();
        if now >= self.period_end.get() {
            self.last_in_period.set(self.last_handle.get());
            self.period_end.set(deadline(document, now + PERIOD));
        }
        let next = self.list.borrow().front().map(|entry| entry.handle);
        if let Some(next) = next {
            self.run(cx, document, next, Some(self.period_end.get()));
        }
    }

    /// <https://w3c.github.io/requestidlecallback/#invoke-idle-callback-timeout-algorithm>
    pub(crate) fn time_out(cx: &mut JSContext, global: &GlobalScope, handle: u32) {
        let document = global
            .downcast::<Window>()
            .expect("Only windows have idle callbacks")
            .Document();
        document.idle_callbacks().run(cx, &document, handle, None);
    }

    fn run(
        &self,
        cx: &mut JSContext,
        document: &Document,
        handle: u32,
        period_end: Option<CrossProcessInstant>,
    ) {
        let Some(callback) = self
            .take(document, handle)
            .map(|callback| callback.root(cx))
        else {
            return;
        };
        let deadline = IdleDeadline::new(cx, document, period_end);
        let _ = callback.Call__(cx, &deadline, ExceptionHandling::Report);
    }
}

/// The milliseconds that callbacks have to wait at least, as timers do.
fn shortest_wait(document: &Document) -> u64 {
    if document.window().throttled() {
        pref!(js_timers_minimum_duration)
    } else {
        0
    }
}

/// When the page has something else to do, at the latest at this end.
/// shortcut: its timers don't count, for when callbacks that use up their time make them too late.
fn deadline(document: &Document, end: CrossProcessInstant) -> CrossProcessInstant {
    match ScriptThread::next_frame() {
        Some(frame) if document.expects_frames() => end.min(frame),
        _ => end,
    }
}

/// <https://w3c.github.io/requestidlecallback/#the-idledeadline-interface>
#[dom_struct]
pub(crate) struct IdleDeadline {
    reflector_: Reflector,
    document: Dom<Document>,
    /// None if the callback runs because of its timeout.
    #[no_trace]
    period_end: Option<CrossProcessInstant>,
}

impl IdleDeadline {
    fn new(
        cx: &mut JSContext,
        document: &Document,
        period_end: Option<CrossProcessInstant>,
    ) -> DomRoot<Self> {
        let deadline = Self {
            reflector_: Reflector::new(),
            document: Dom::from_ref(document),
            period_end,
        };
        reflect_dom_object(cx, Box::new(deadline), document.window())
    }
}

impl IdleDeadlineMethods<crate::DomTypeHolder> for IdleDeadline {
    /// <https://w3c.github.io/requestidlecallback/#dom-idledeadline-timeremaining>
    fn TimeRemaining(&self) -> Finite<f64> {
        let left = self.period_end.map_or(Duration::ZERO, |end| {
            coarse(deadline(&self.document, end)) - coarse(CrossProcessInstant::now())
        });
        left.max(Duration::ZERO).to_dom_high_res_time_stamp()
    }

    /// <https://w3c.github.io/requestidlecallback/#dom-idledeadline-didtimeout>
    fn DidTimeout(&self) -> bool {
        self.period_end.is_none()
    }
}
