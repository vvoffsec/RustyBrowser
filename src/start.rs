//! What an empty tab shows. It's no web page: the browser draws it itself, and no website hears of it.

use std::collections::BTreeSet;
use std::rc::Rc;

use egui::{Pos2, Rect};
use servo::WindowRenderingContext;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::window::Window;

use crate::over::{Answer, Over, Start, What};

/// What it was worked out from.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    /// The number of the tab.
    pub tab: u64,
    /// Those of the history, the bookmarks and their folders.
    pub versions: [u64; 3],
    pub is_ready: bool,
    pub has_bar: bool,
    pub shows_most_visited: bool,
    pub not_at_start: BTreeSet<String>,
}

pub struct StartPage {
    over: Over,
    what: What,
    state: Option<(State, Rect)>,
    /// Something happened to it, or still moves.
    is_old: bool,
}

impl StartPage {
    pub fn new(window: Rc<Window>, context: &Rc<WindowRenderingContext>) -> Result<Self, String> {
        Ok(Self {
            over: Over::new(window, context)?,
            what: What::Start(Start::default()),
            state: None,
            is_old: true,
        })
    }

    pub fn hear(&mut self, event: &WindowEvent) {
        self.over.hear(event);
        self.is_old = true;
    }

    pub fn contains(&self, pixel: Pos2) -> bool {
        self.over.contains(pixel)
    }

    pub fn has_keyboard(&self) -> bool {
        self.over.has_keyboard()
    }

    /// Gives the keyboard to its first website. Returns whether there is one.
    pub fn enter(&mut self) -> bool {
        let What::Start(start) = &mut self.what else {
            return false;
        };
        let has_some = !start.visited.is_empty() || !start.marked.is_empty();
        start.gets_keyboard = has_some;
        self.is_old = true;
        has_some
    }

    pub fn leave(&mut self) {
        self.over.change();
        self.is_old = true;
    }

    /// Works it out again if it has changed. `fill` finds out what is in it. Returns the answer, and
    /// whether something moves, so that there has to be another picture.
    pub fn update(
        &mut self,
        state: State,
        room: Rect,
        fill: impl FnOnce() -> Start,
    ) -> (Option<Answer>, bool) {
        let last = self.state.as_ref();
        let is_same = last.is_some_and(|(last, _)| *last == state);
        if is_same && last.is_some_and(|(_, last)| *last == room) && !self.is_old {
            return (None, false);
        }
        if !is_same {
            if last.is_none_or(|(last, _)| last.tab != state.tab) {
                self.over.change();
            }
            self.what = What::Start(fill());
        }
        self.state = Some((state, room));
        let (answer, moves) = self.over.update(&mut self.what, room);
        self.is_old = moves;
        (answer, moves)
    }

    /// Draws it, but only below `end`, where the bar ends.
    pub fn draw(&mut self, window: PhysicalSize<u32>, end: u32) {
        self.over.draw_below(window, end);
    }
}
