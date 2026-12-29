/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Checks what page processes tell the part of the browser that draws.
//!
//! Drawing messages name tabs, pages, images and fonts. [`PaintRules`] knows which of them belong
//! to which process. The constellation adds to it when it makes or closes a page, so no message
//! has to wait for the constellation. Each process has its own thread here that reads its
//! messages, checks them and passes them on.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use fonts::FontIdentifier;
use log::{error, warn};
use paint_api::display_list::PaintDisplayListInfo;
use paint_api::viewport_description::ViewportDescription;
use paint_api::{
    CrossProcessPaintApi, ImageUpdate, PaintMessage, PaintProxy, PipelineExitSource,
    SerializableImageData,
};
use servo_base::Epoch;
use servo_base::generic_channel::{
    self, GenericCallback, GenericReceiver, GenericSender, GenericSharedMemory, ReceiveError,
    SendError,
};
use servo_base::id::{PainterId, PipelineId, PipelineNamespaceId, ScriptEventLoopId, WebViewId};
use servo_config::pref;
use servo_url::Host;
use webrender_api::{
    BuiltDisplayList, DisplayListPayload, FontInstanceKey, FontKey, FontVariation, IdNamespace,
    ImageDescriptor, ImageDescriptorFlags, ImageFormat, ImageKey,
};

use crate::display_lists::{self, Depth, Drawing, finite_vector, page_id};
use crate::font_messages;
use crate::site::Site;

pub(crate) type Refused = &'static str;

/// How long a page can hold back new frames of its window, to wait for its canvases.
const LONGEST_CANVAS_WAIT: Duration = Duration::from_secs(5);

/// How many pages of a process the constellation may not know yet.
const MOST_EARLY_PAGES: usize = 5_000;
/// How many frames that have closed are remembered for the page around them. Its next display
/// list can still show them.
const MOST_CLOSED_FRAMES: usize = 64;
const MOST_IMAGES: usize = 200_000;
const MOST_ENDED_IMAGES: usize = 100_000;
const MOST_FONTS: usize = 20_000;
pub(crate) const MOST_FONT_VARIATIONS: usize = 100;
/// For the images and the web fonts of a process together.
const MOST_BYTES: u64 = 4 << 30;

/// A process waits for the browser after this many messages, or this many bytes of display
/// lists, so that it can't send them faster than the browser handles them.
const MOST_UNHANDLED_MESSAGES: usize = 64;
const MOST_UNHANDLED_BYTES: usize = 16 << 20;

const BROWSER_ONLY: Refused = "only the browser itself may send it";
const OTHER_PAGE: Refused = "it's about a page that the process doesn't have";
const OTHER_TAB: Refused = "it's about a tab that the process has no page in";
const OTHER_IMAGE: Refused = "it's about an image that the process doesn't have";
const OTHER_FONT: Refused = "it's about a font that the process doesn't have";
const OTHER_FRAME: Refused = "it shows a page that isn't a frame of this page";
const TOO_MANY: Refused = "the process has too many of these";
const NOT_A_NUMBER: Refused = "it has a value that isn't a number";
const NO_CHANNEL: Refused = "there's no channel to pass it on";

fn ensure(allowed: bool, reason: Refused) -> Result<(), Refused> {
    allowed.then_some(()).ok_or(reason)
}

struct Page {
    process: ScriptEventLoopId,
    tab: WebViewId,
    /// The page around this frame.
    parent: Option<PipelineId>,
    /// The site of the tab's main page, unless that one has none. It stays the same as long as
    /// the page exists.
    top_site: Option<Host>,
    /// The constellation doesn't know this page yet.
    is_early: bool,
    exited: PipelineExitSource,
    /// Frames of this page that have closed.
    closed_frames: VecDeque<PipelineId>,
    /// What its last display list shows.
    frames: Vec<(PipelineId, Depth)>,
    web_fonts: HashSet<FontInstanceKey>,
    depth: Depth,
}

impl Page {
    fn new(process: ScriptEventLoopId, tab: WebViewId, parent: Option<PipelineId>) -> Self {
        Self {
            process,
            tab,
            parent,
            top_site: None,
            is_early: false,
            exited: PipelineExitSource::empty(),
            closed_frames: VecDeque::new(),
            frames: Vec::new(),
            web_fonts: HashSet::new(),
            depth: Depth::default(),
        }
    }
}

struct Image {
    /// False as long as only the key has been given out.
    exists: bool,
    bytes: u64,
    /// The size of all frames of an animated image together.
    animated: Option<usize>,
    /// The last update that the browser has seen.
    seen: Option<Epoch>,
    /// The update that new frames wait for, and since when.
    waits_for: Option<(Epoch, Instant)>,
}

enum FontInstance {
    /// The key has been given out, but there's no font yet.
    Given,
    Web(FontKey),
    /// A font of the system. The browser may not have heard of it yet if it isn't settled.
    System {
        is_settled: bool,
    },
}

#[derive(Default)]
struct Process {
    /// The site whose data the process may use.
    site: Option<Host>,
    images: HashMap<ImageKey, Image>,
    /// Images that are gone, but that a display list can still name.
    ended_images: BTreeSet<(u32, u32)>,
    /// The web fonts of the process, with their size once they are there.
    fonts: HashMap<FontKey, Option<u64>>,
    font_instances: HashMap<FontInstanceKey, FontInstance>,
    /// Web fonts that go away when no page draws with them any more.
    leaving_fonts: HashSet<FontKey>,
    leaving_instances: HashSet<FontInstanceKey>,
    /// The fonts of the system that the process has been told about.
    system_fonts: HashSet<FontIdentifier>,
    bytes: u64,
}

impl Process {
    fn give_image_key(&mut self, key: ImageKey) -> Result<(), Refused> {
        ensure(self.images.len() < MOST_IMAGES, TOO_MANY)?;
        self.images.entry(key).or_insert(Image {
            exists: false,
            bytes: 0,
            animated: None,
            seen: None,
            waits_for: None,
        });
        Ok(())
    }

    fn has_or_had_image(&self, key: &ImageKey) -> bool {
        self.images.contains_key(key) || self.ended_images.contains(&(key.0.0, key.1))
    }

    fn end_image(&mut self, key: ImageKey) {
        if let Some(image) = self.images.remove(&key) {
            self.bytes -= image.bytes;
        }
        self.ended_images.insert((key.0.0, key.1));
        if self.ended_images.len() > MOST_ENDED_IMAGES {
            self.ended_images.pop_first();
        }
    }

    fn check_image_update(
        &mut self,
        painter: PainterId,
        update: &ImageUpdate,
    ) -> Result<(), Refused> {
        let (ImageUpdate::AddImage(key, ..)
        | ImageUpdate::DeleteImage(key)
        | ImageUpdate::UpdateImage(key, ..)
        | ImageUpdate::UpdateImageForAnimation(key, _)) = update;
        let key = *key;
        ensure(PainterId::from(key) == painter, OTHER_IMAGE)?;
        let image = self.images.get_mut(&key).ok_or(OTHER_IMAGE)?;

        let new_bytes = match update {
            ImageUpdate::AddImage(_, descriptor, data, is_animated) => {
                ensure(!image.exists, "there's such an image already")?;
                let length = check_image(descriptor, data)?;
                ensure(self.bytes + length as u64 <= MOST_BYTES, TOO_MANY)?;
                image.exists = true;
                image.animated = is_animated.then_some(length);
                length as u64
            }
            ImageUpdate::UpdateImage(_, descriptor, data, epoch) => {
                ensure(image.exists, OTHER_IMAGE)?;
                let length = check_image(descriptor, data)? as u64;
                ensure(self.bytes - image.bytes + length <= MOST_BYTES, TOO_MANY)?;
                image.saw(*epoch);
                length
            }
            ImageUpdate::UpdateImageForAnimation(_, descriptor) => {
                let length = image.animated.ok_or(OTHER_IMAGE)?;
                return check_image_size(descriptor, length);
            }
            ImageUpdate::DeleteImage(_) => {
                self.end_image(key);
                return Ok(());
            }
        };
        self.bytes = self.bytes - image.bytes + new_bytes;
        image.bytes = new_bytes;
        Ok(())
    }
}

impl Image {
    fn saw(&mut self, epoch: Option<Epoch>) {
        self.seen = self.seen.max(epoch);
        if self
            .waits_for
            .is_some_and(|(epoch, _)| self.seen >= Some(epoch))
        {
            self.waits_for = None;
        }
    }
}

/// Returns the length of the image.
fn check_image(
    descriptor: &ImageDescriptor,
    data: &SerializableImageData,
) -> Result<usize, Refused> {
    let SerializableImageData::Raw(data) = data else {
        return Err(BROWSER_ONLY);
    };
    check_image_size(descriptor, data.len())?;
    Ok(data.len())
}

fn check_image_size(descriptor: &ImageDescriptor, length: usize) -> Result<(), Refused> {
    const BAD_SIZE: Refused = "the size of an image doesn't fit its data";
    ensure(
        matches!(
            descriptor.format,
            ImageFormat::R8 | ImageFormat::BGRA8 | ImageFormat::RGBA8
        ),
        "pages don't use images of this kind",
    )?;
    let (width, height) = (descriptor.size.width, descriptor.size.height);
    ensure(width > 0 && height > 0 && descriptor.offset >= 0, BAD_SIZE)?;
    let row = i64::from(width) * i64::from(descriptor.format.bytes_per_pixel());
    let stride = descriptor.stride.map_or(row, i64::from);
    ensure(stride >= row, BAD_SIZE)?;
    let end = stride
        .checked_mul(i64::from(height))
        .and_then(|size| size.checked_add(i64::from(descriptor.offset)));
    // WebRender counts in this type.
    let fits = i32::try_from(length).is_ok()
        && end.is_some_and(|end| usize::try_from(end).is_ok_and(|end| end <= length));
    ensure(fits, BAD_SIZE)
}

pub(crate) fn check_variations(variations: &[FontVariation]) -> Result<(), Refused> {
    ensure(variations.len() <= MOST_FONT_VARIATIONS, TOO_MANY)?;
    ensure(
        variations
            .iter()
            .all(|variation| variation.value.is_finite()),
        NOT_A_NUMBER,
    )
}

/// A canvas that new frames wait for.
struct CanvasWait {
    process: ScriptEventLoopId,
    key: ImageKey,
    since: Instant,
}

/// What to send before and after a display list.
#[derive(Default)]
struct Around {
    before: Vec<PaintMessage>,
    after: Vec<PaintMessage>,
}

#[derive(Default)]
struct Rules {
    processes: HashMap<ScriptEventLoopId, Process>,
    pages: HashMap<PipelineId, Page>,
    /// The page that shows each frame, by its last display list.
    shown_in: HashMap<PipelineId, PipelineId>,
    namespaces: HashMap<PipelineNamespaceId, ScriptEventLoopId>,
    canvas_waits: Option<Sender<CanvasWait>>,
}

impl Rules {
    fn process(&mut self, id: ScriptEventLoopId) -> Result<&mut Process, Refused> {
        self.processes.get_mut(&id).ok_or("its process has ended")
    }

    fn has_page_in(&self, process: ScriptEventLoopId, tab: WebViewId) -> bool {
        self.pages
            .values()
            .any(|page| page.process == process && page.tab == tab)
    }

    fn has_page_drawn_by(&self, process: ScriptEventLoopId, painter: PainterId) -> bool {
        self.pages
            .values()
            .any(|page| page.process == process && PainterId::from(page.tab) == painter)
    }

    fn may_name(&self, process: ScriptEventLoopId, page: PipelineId) -> bool {
        self.namespaces.get(&page.namespace_id) == Some(&process)
    }

    /// Checks that a page belongs to a process and is in this tab. A process makes the ids for
    /// new frames itself, and it can draw them before the constellation hears of them.
    fn own_page(
        &mut self,
        process: ScriptEventLoopId,
        tab: WebViewId,
        id: PipelineId,
    ) -> Result<(), Refused> {
        if let Some(page) = self.pages.get(&id) {
            ensure(page.process == process && page.tab == tab, OTHER_PAGE)?;
            return ensure(
                !page.exited.contains(PipelineExitSource::Script),
                "the page has closed",
            );
        }
        self.process(process)?;
        ensure(
            self.may_name(process, id) && self.has_page_in(process, tab),
            OTHER_PAGE,
        )?;
        let early = self
            .pages
            .values()
            .filter(|page| page.process == process && page.is_early);
        ensure(early.count() < MOST_EARLY_PAGES, TOO_MANY)?;
        let mut page = Page::new(process, tab, None);
        page.is_early = true;
        self.pages.insert(id, page);
        Ok(())
    }

    fn own_main_page(&self, process: ScriptEventLoopId, tab: WebViewId) -> Result<(), Refused> {
        let is_own = self.pages.values().any(|page| {
            page.process == process && page.tab == tab && page.parent.is_none() && !page.is_early
        });
        ensure(is_own, OTHER_TAB)
    }

    /// Whether a page may show another one in a frame.
    fn may_show(&self, page: PipelineId, frame: PipelineId) -> bool {
        let Some(outer) = self.pages.get(&page) else {
            return false;
        };
        if frame == page {
            return false;
        }
        match self.pages.get(&frame) {
            Some(inner) if inner.is_early => {
                inner.process == outer.process && inner.tab == outer.tab
            }
            Some(inner) => inner.parent == Some(page),
            None => self.may_name(outer.process, frame) || outer.closed_frames.contains(&frame),
        }
    }

    /// Checks a message that isn't a display list and needs no answer. Returns what to pass on.
    fn check(
        &mut self,
        process: ScriptEventLoopId,
        message: PaintMessage,
    ) -> Result<Vec<PaintMessage>, Refused> {
        // While it ends, a process still says what it doesn't need any more.
        if !self.processes.contains_key(&process) {
            return Ok(Vec::new());
        }
        match message {
            PaintMessage::SendInitialTransaction(tab, page) => {
                let page = page_id(page).ok_or(OTHER_PAGE)?;
                self.own_page(process, tab, page)?;
                self.show(page, Vec::new(), HashSet::new(), Depth::default());
            },
            PaintMessage::UpdateEpoch {
                webview_id,
                pipeline_id,
                ..
            } => self.own_page(process, webview_id, pipeline_id)?,
            PaintMessage::GenerateImageKeysForPipeline(tab, page) => {
                self.own_page(process, tab, page)?;
                ensure(self.process(process)?.images.len() < MOST_IMAGES, TOO_MANY)?;
            },
            PaintMessage::ScrollNodeByDelta(tab, page, delta, node) => {
                ensure(node.1 == page, OTHER_PAGE)?;
                ensure(finite_vector(delta), NOT_A_NUMBER)?;
                self.own_page(process, tab, page_id(page).ok_or(OTHER_PAGE)?)?;
            },
            PaintMessage::ScrollViewportByDelta(tab, delta) => {
                ensure(finite_vector(delta), NOT_A_NUMBER)?;
                self.own_main_page(process, tab)?;
            },
            PaintMessage::Viewport(tab, ref description) => {
                ensure(pref!(viewport_meta_enabled), "this is turned off")?;
                check_viewport(description)?;
                self.own_main_page(process, tab)?;
            },
            PaintMessage::PipelineExited(tab, page, source) => {
                ensure(source == PipelineExitSource::Script, BROWSER_ONLY)?;
                // Pages say this twice when the process ends.
                let has_exited = self.pages.get(&page).is_none_or(|page| {
                    page.process == process && page.exited.contains(PipelineExitSource::Script)
                });
                if has_exited {
                    return Ok(Vec::new());
                }
                self.own_page(process, tab, page)?;
                let mut messages = vec![message];
                messages.extend(self.page_exited(page, source));
                return Ok(messages);
            },

            PaintMessage::GenerateFrame(mut painters) => {
                painters.retain(|painter| self.has_page_drawn_by(process, *painter));
                ensure(!painters.is_empty(), OTHER_TAB)?;
                return Ok(vec![PaintMessage::GenerateFrame(painters)]);
            },
            PaintMessage::UpdateImages(painter, mut updates) => {
                let process = self.process(process)?;
                let mut result = Ok(());
                updates.retain(|update| {
                    let checked = process.check_image_update(painter, update);
                    result = result.and(checked);
                    checked.is_ok()
                });
                if updates.is_empty() {
                    result?;
                } else if let Err(reason) = result {
                    error!("Refused an image of a page process: {reason}");
                }
                return Ok(vec![PaintMessage::UpdateImages(painter, updates)]);
            },
            PaintMessage::DelayNewFrameForCanvas(tab, page, epoch, keys) => {
                self.own_page(process, tab, page)?;
                let keys = self.wait_for_canvases(process, tab, epoch, keys)?;
                return Ok(vec![PaintMessage::DelayNewFrameForCanvas(
                    tab, page, epoch, keys,
                )]);
            },
            PaintMessage::AddFontInstance(painter, key, font, size, _, _, ref variations) => {
                check_variations(variations)?;
                ensure(size.is_finite() && size >= 0.0, NOT_A_NUMBER)?;
                ensure(
                    PainterId::from(key) == painter && PainterId::from(font) == painter,
                    OTHER_FONT,
                )?;
                let process = self.process(process)?;
                ensure(
                    process.fonts.get(&font).is_some_and(Option::is_some)
                        && !process.leaving_fonts.contains(&font),
                    OTHER_FONT,
                )?;
                match process.font_instances.get_mut(&key) {
                    Some(instance @ FontInstance::Given) => *instance = FontInstance::Web(font),
                    _ => return Err(OTHER_FONT),
                }
            },
            PaintMessage::RemoveFonts(_, fonts, instances) => {
                let known = self.process(process)?;
                let fonts = fonts
                    .into_iter()
                    .filter(|key| known.fonts.contains_key(key));
                known.leaving_fonts.extend(fonts);
                let instances = instances.into_iter().filter(|key| {
                    let instance = known.font_instances.get(key);
                    matches!(instance, Some(FontInstance::Web(_) | FontInstance::Given))
                });
                known.leaving_instances.extend(instances);
                return Ok(self.remove_unused_fonts(process));
            },

            // These need more than the rules, see `Checkpoint`.
            PaintMessage::SendDisplayList { .. }
            | PaintMessage::GenerateImageKey(..)
            | PaintMessage::AddFont(..)
            // The rest never comes from a page.
            | PaintMessage::ChangeRunningAnimationsState(..)
            | PaintMessage::SetFrameTreeForWebView(..)
            | PaintMessage::SetThrottled(..)
            | PaintMessage::NewWebRenderFrameReady(..)
            | PaintMessage::GenerateFontKeys(..)
            | PaintMessage::AddSystemFont(..)
            | PaintMessage::CollectMemoryReport(_)
            | PaintMessage::ScreenshotReadinessReponse(..) => return Err(BROWSER_ONLY),
        }
        Ok(vec![message])
    }

    /// Checks what a display list names. The rest of it has been checked already.
    fn check_display_list(
        &mut self,
        process: ScriptEventLoopId,
        tab: WebViewId,
        info: &mut PaintDisplayListInfo,
        drawing: Drawing,
    ) -> Result<Around, Refused> {
        let page = page_id(info.pipeline_id).ok_or(OTHER_PAGE)?;
        self.own_page(process, tab, page)?;

        let own = self.process(process)?;
        ensure(
            drawing.images.iter().all(|key| own.has_or_had_image(key)),
            OTHER_IMAGE,
        )?;
        let mut web_fonts = HashSet::new();
        for key in &drawing.fonts {
            ensure(PainterId::from(*key) == PainterId::from(tab), OTHER_FONT)?;
            match own.font_instances.get(key) {
                Some(FontInstance::Web(_)) => {
                    web_fonts.insert(*key);
                }
                Some(FontInstance::System { is_settled: true }) => {}
                _ => return Err(OTHER_FONT),
            }
        }

        // The pages around this one, and how deep it is in them.
        let mut around = HashSet::new();
        let mut outside = Depth::default();
        let mut inner = page;
        while let Some(outer) = self.shown_in.get(&inner) {
            let frames = self.pages.get(outer).map(|page| page.frames.as_slice());
            let frame = frames.and_then(|frames| frames.iter().find(|(id, _)| *id == inner));
            outside = outside.plus(frame.map(|(_, depth)| *depth).unwrap_or_default());
            if !around.insert(*outer) {
                break;
            }
            inner = *outer;
        }
        ensure(
            !outside.plus(drawing.depth).is_too_deep(),
            "a display list is nested too deep in other pages",
        )?;

        let mut frames = Vec::new();
        let mut seen = HashSet::new();
        for (id, depth) in drawing.frames {
            let frame = page_id(id).ok_or(OTHER_FRAME)?;
            ensure(
                self.may_show(page, frame)
                    && seen.insert(frame)
                    && !around.contains(&frame)
                    && self.shown_in.get(&frame).is_none_or(|outer| *outer == page),
                OTHER_FRAME,
            )?;
            frames.push((frame, depth));
        }
        info.iframes
            .retain(|id, _| page_id(*id).is_some_and(|frame| self.may_show(page, frame)));
        // These are kept for each frame until it's shown. Pages only use them if they are on.
        if !pref!(largest_contentful_paint_enabled) {
            info.lcp_candidate = None;
        }
        if !pref!(container_timing_enabled) {
            info.container_timing_candidates.clear();
        }

        let mut messages = Around::default();
        // What's in a frame can't keep the page around it from being shown.
        for (frame, depth) in &frames {
            if outside
                .plus(*depth)
                .plus(self.depth_of(*frame))
                .is_too_deep()
            {
                messages
                    .before
                    .push(PaintMessage::SendInitialTransaction(tab, (*frame).into()));
                self.show(*frame, Vec::new(), HashSet::new(), Depth::default());
            }
        }
        self.show(page, frames, web_fonts, drawing.depth);
        messages.after = self.remove_unused_fonts(process);
        Ok(messages)
    }

    /// How deep a page is, with the frames in it.
    fn depth_of(&self, page: PipelineId) -> Depth {
        let Some(page) = self.pages.get(&page) else {
            return Depth::default();
        };
        page.frames.iter().fold(page.depth, |all, (frame, depth)| {
            all.max(depth.plus(self.depth_of(*frame)))
        })
    }

    /// Remembers what a page shows from now on.
    fn show(
        &mut self,
        id: PipelineId,
        frames: Vec<(PipelineId, Depth)>,
        web_fonts: HashSet<FontInstanceKey>,
        depth: Depth,
    ) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        for (frame, _) in &page.frames {
            self.shown_in.remove(frame);
        }
        for (frame, _) in &frames {
            self.shown_in.insert(*frame, id);
        }
        page.frames = frames;
        page.web_fonts = web_fonts;
        page.depth = depth;
    }

    fn page_exited(&mut self, id: PipelineId, source: PipelineExitSource) -> Vec<PaintMessage> {
        let Some(page) = self.pages.get_mut(&id) else {
            return Vec::new();
        };
        page.exited |= source;
        if page.exited.is_all() {
            self.remove_page(id)
        } else {
            Vec::new()
        }
    }

    fn remove_page(&mut self, id: PipelineId) -> Vec<PaintMessage> {
        let Some(page) = self.pages.remove(&id) else {
            return Vec::new();
        };
        for (frame, _) in &page.frames {
            self.shown_in.remove(frame);
        }
        if let Some(outer) = page.parent.and_then(|parent| self.pages.get_mut(&parent)) {
            outer.closed_frames.push_back(id);
            if outer.closed_frames.len() > MOST_CLOSED_FRAMES {
                outer.closed_frames.pop_front();
            }
        }
        let mut messages = Vec::new();
        if !page.web_fonts.is_empty() {
            // The browser keeps drawing a page that has gone until something else changes, so
            // its fonts couldn't be removed.
            messages.push(PaintMessage::SendInitialTransaction(page.tab, id.into()));
            messages.push(PaintMessage::PipelineExited(
                page.tab,
                id,
                PipelineExitSource::all(),
            ));
        }
        messages.extend(self.remove_unused_fonts(page.process));
        messages
    }

    /// Removes the web fonts that a process doesn't need any more, once no page draws with them.
    fn remove_unused_fonts(&mut self, id: ScriptEventLoopId) -> Vec<PaintMessage> {
        let Some(process) = self.processes.get_mut(&id) else {
            return Vec::new();
        };
        if process.leaving_fonts.is_empty() && process.leaving_instances.is_empty() {
            return Vec::new();
        }

        let mut drawn_fonts = HashSet::new();
        let mut drawn_instances = HashSet::new();
        for page in self.pages.values().filter(|page| page.process == id) {
            for key in &page.web_fonts {
                drawn_instances.insert(*key);
                if let Some(FontInstance::Web(font)) = process.font_instances.get(key) {
                    drawn_fonts.insert(*font);
                }
            }
        }

        let mut removed: HashMap<PainterId, (Vec<FontKey>, Vec<FontInstanceKey>)> = HashMap::new();
        let mut removed_fonts = HashSet::new();
        process.leaving_fonts.retain(|key| {
            if drawn_fonts.contains(key) {
                return true;
            }
            if let Some(bytes) = process.fonts.remove(key) {
                process.bytes -= bytes.unwrap_or_default();
            }
            removed_fonts.insert(*key);
            removed.entry((*key).into()).or_default().0.push(*key);
            false
        });
        process.font_instances.retain(|key, instance| {
            let font_is_gone =
                matches!(instance, FontInstance::Web(font) if removed_fonts.contains(font));
            let is_leaving =
                process.leaving_instances.contains(key) && !drawn_instances.contains(key);
            if font_is_gone || is_leaving {
                removed.entry((*key).into()).or_default().1.push(*key);
                return false;
            }
            true
        });
        process
            .leaving_instances
            .retain(|key| process.font_instances.contains_key(key));
        removed
            .into_iter()
            .map(|(painter, (fonts, instances))| {
                PaintMessage::RemoveFonts(painter, fonts, instances)
            })
            .collect()
    }

    /// Returns the canvases that a page may wait for.
    fn wait_for_canvases(
        &mut self,
        id: ScriptEventLoopId,
        tab: WebViewId,
        epoch: Epoch,
        mut keys: Vec<ImageKey>,
    ) -> Result<Vec<ImageKey>, Refused> {
        let waits = self.canvas_waits.clone();
        let process = self.process(id)?;
        keys.retain(|key| {
            PainterId::from(*key) == PainterId::from(tab) && process.images.contains_key(key)
        });
        ensure(!keys.is_empty(), OTHER_IMAGE)?;
        for key in &keys {
            let Some(image) = process.images.get_mut(key) else {
                continue;
            };
            if image.seen >= Some(epoch) {
                continue;
            }
            if let Some((waits_for, _)) = &mut image.waits_for {
                *waits_for = (*waits_for).max(epoch);
                continue;
            }
            let since = Instant::now();
            image.waits_for = Some((epoch, since));
            if let Some(waits) = &waits {
                let _ = waits.send(CanvasWait {
                    process: id,
                    key: *key,
                    since,
                });
            }
        }
        Ok(keys)
    }

    /// Lets the browser show new frames again if it has waited too long for a canvas.
    fn end_canvas_wait(&mut self, wait: &CanvasWait) -> Option<PaintMessage> {
        let process = self.processes.get_mut(&wait.process)?;
        let image = process.images.get_mut(&wait.key)?;
        let (epoch, since) = image.waits_for?;
        if since != wait.since {
            return None;
        }
        image.saw(Some(epoch));
        let update = if !image.exists {
            ImageUpdate::DeleteImage(wait.key)
        } else {
            let empty =
                ImageDescriptor::new(1, 1, ImageFormat::BGRA8, ImageDescriptorFlags::empty());
            let data = SerializableImageData::Raw(GenericSharedMemory::from_bytes(&[0; 4]));
            ImageUpdate::UpdateImage(wait.key, empty, data, Some(epoch))
        };
        let updates = std::iter::once(update).collect();
        Some(PaintMessage::UpdateImages(wait.key.into(), updates))
    }

    fn keep_only(&mut self, running: &HashSet<ScriptEventLoopId>) -> Vec<PaintMessage> {
        let mut messages = Vec::new();
        self.namespaces
            .retain(|_, process| running.contains(process));
        let ended: Vec<_> = self
            .processes
            .keys()
            .filter(|id| !running.contains(id))
            .copied()
            .collect();
        for id in ended {
            if let Some(process) = self.processes.get_mut(&id) {
                process.leaving_fonts.extend(process.fonts.keys());
                process.leaving_instances.extend(
                    process
                        .font_instances
                        .iter()
                        .filter(|(_, font)| !matches!(font, FontInstance::System { .. }))
                        .map(|(key, _)| key),
                );
            }
            let pages: Vec<_> = self
                .pages
                .iter()
                .filter(|(_, page)| page.process == id)
                .map(|(page, details)| (*page, details.tab))
                .collect();
            for (page, tab) in pages {
                messages.push(PaintMessage::PipelineExited(
                    tab,
                    page,
                    PipelineExitSource::all(),
                ));
                messages.extend(self.remove_page(page));
            }
            messages.extend(self.remove_unused_fonts(id));
            let images = self.processes.remove(&id).map(|process| process.images);
            messages.extend(images.into_iter().flatten().map(|(key, _)| {
                let updates = std::iter::once(ImageUpdate::DeleteImage(key)).collect();
                PaintMessage::UpdateImages(key.into(), updates)
            }));
        }
        messages
    }
}

fn check_viewport(description: &ViewportDescription) -> Result<(), Refused> {
    let scales = [
        description.minimum_scale.get(),
        description.initial_scale.get(),
        description.maximum_scale.get(),
    ];
    ensure(scales.iter().all(|scale| scale.is_finite()), NOT_A_NUMBER)?;
    ensure(
        scales[0] <= scales[2],
        "the smallest zoom is larger than the largest",
    )
}

/// Which tabs, pages, images and fonts belong to which page process.
#[derive(Clone)]
pub(crate) struct PaintRules {
    rules: Arc<Mutex<Rules>>,
    paint: PaintProxy,
}

impl PaintRules {
    pub(crate) fn new(paint: PaintProxy) -> Self {
        Self {
            rules: Default::default(),
            paint,
        }
    }

    /// Everything is sent while this is held, so that it arrives in the order it's checked.
    fn lock(&self) -> MutexGuard<'_, Rules> {
        self.rules.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send_all(&self, _rules: &MutexGuard<'_, Rules>, messages: Vec<PaintMessage>) {
        for message in messages {
            self.paint.send(message);
        }
    }

    /// Starts the checkpoint for a new page process, and returns the channel for the process.
    pub(crate) fn start(
        &self,
        process: ScriptEventLoopId,
        site: &Site,
    ) -> Result<CrossProcessPaintApi, SendError> {
        let (sender, receiver) = GenericCallback::new_blocking()?;
        let details = Process {
            site: site.data().cloned(),
            ..Default::default()
        };
        self.lock().processes.insert(process, details);
        let checkpoint = Checkpoint {
            process,
            rules: self.clone(),
            unhandled_messages: 0,
            unhandled_bytes: 0,
        };
        thread::Builder::new()
            .name("PagePaint".to_owned())
            .spawn(move || checkpoint.run(receiver))?;
        Ok(CrossProcessPaintApi::new(sender))
    }

    /// Ids in this namespace are made by this process.
    pub(crate) fn add_namespace(&self, id: PipelineNamespaceId, process: ScriptEventLoopId) {
        self.lock().namespaces.insert(id, process);
    }

    /// Has to be called before the process hears of the page.
    pub(crate) fn page_opened(
        &self,
        id: PipelineId,
        process: ScriptEventLoopId,
        tab: WebViewId,
        parent: Option<PipelineId>,
    ) {
        let mut rules = self.lock();
        let Some(details) = rules.processes.get(&process) else {
            return;
        };
        let top_site = match parent {
            Some(parent) => rules
                .pages
                .get(&parent)
                .and_then(|page| page.top_site.clone()),
            None => details.site.clone(),
        };
        match rules.pages.get_mut(&id) {
            // The process has drawn it already.
            Some(page) if page.process == process && page.tab == tab => {
                page.parent = parent;
                page.top_site = top_site;
                page.is_early = false;
            }
            known => {
                if known.is_some() {
                    rules.show(id, Vec::new(), HashSet::new(), Depth::default());
                }
                let mut page = Page::new(process, tab, parent);
                page.top_site = top_site;
                rules.pages.insert(id, page);
            }
        }
    }

    /// Has to be called after the browser has told `Paint`.
    pub(crate) fn page_closed(&self, id: PipelineId, source: PipelineExitSource) {
        let mut rules = self.lock();
        let messages = rules.page_exited(id, source);
        self.send_all(&rules, messages);
    }

    /// Returns whether the process may have these keys.
    pub(crate) fn give_image_keys(&self, process: ScriptEventLoopId, keys: &[ImageKey]) -> bool {
        let mut rules = self.lock();
        let Ok(process) = rules.process(process) else {
            return false;
        };
        keys.iter().all(|key| process.give_image_key(*key).is_ok())
    }

    /// Forgets the processes that have ended, and removes what they have left.
    pub(crate) fn keep_only(&self, running: &HashSet<ScriptEventLoopId>) {
        let mut rules = self.lock();
        let messages = rules.keep_only(running);
        self.send_all(&rules, messages);
    }

    // For `gate`.

    pub(crate) fn has_page_in(&self, process: ScriptEventLoopId, tab: WebViewId) -> bool {
        self.lock().has_page_in(process, tab)
    }

    /// This includes new frames that only their process knows yet.
    pub(crate) fn has_page(&self, process: ScriptEventLoopId, page: PipelineId) -> bool {
        let rules = self.lock();
        let known = rules.pages.get(&page);
        known.map_or(rules.may_name(process, page), |page| {
            page.process == process
        })
    }

    /// The site of the main page around `page`. A page that isn't known yet, or that a request
    /// doesn't name, counts as one of the process's pages in `tab` if they all have the same.
    /// There's none for processes without a site of their own.
    pub(crate) fn top_site(
        &self,
        process: ScriptEventLoopId,
        page: Option<PipelineId>,
        tab: Option<WebViewId>,
    ) -> Option<Host> {
        let rules = self.lock();
        rules.processes.get(&process)?.site.as_ref()?;
        let is_own = |page: &&Page| page.process == process && !page.is_early;
        if let Some(page) = page.and_then(|id| rules.pages.get(&id)).filter(is_own) {
            return page.top_site.clone();
        }
        let mut sites = rules
            .pages
            .values()
            .filter(is_own)
            .filter(|page| Some(page.tab) == tab)
            .map(|page| &page.top_site);
        let first = sites.next()?;
        sites
            .all(|site| site == first)
            .then(|| first.clone())
            .flatten()
    }

    // For `font_messages`.

    pub(crate) fn check_painter(
        &self,
        process: ScriptEventLoopId,
        painter: PainterId,
    ) -> Result<(), Refused> {
        let rules = self.lock();
        ensure(rules.has_page_drawn_by(process, painter), OTHER_TAB)
    }

    pub(crate) fn give_system_fonts(
        &self,
        process: ScriptEventLoopId,
        fonts: impl Iterator<Item = FontIdentifier>,
    ) {
        if let Ok(process) = self.lock().process(process) {
            process.system_fonts.extend(fonts);
        }
    }

    pub(crate) fn check_system_font(
        &self,
        process: ScriptEventLoopId,
        font: &FontIdentifier,
    ) -> Result<(), Refused> {
        let mut rules = self.lock();
        let process = rules.process(process)?;
        ensure(process.font_instances.len() < MOST_FONTS, TOO_MANY)?;
        ensure(process.system_fonts.contains(font), OTHER_FONT)
    }

    pub(crate) fn give_system_font_instance(
        &self,
        process: ScriptEventLoopId,
        key: FontInstanceKey,
    ) -> Result<(), Refused> {
        let mut rules = self.lock();
        let instances = &mut rules.process(process)?.font_instances;
        instances
            .entry(key)
            .or_insert(FontInstance::System { is_settled: false });
        Ok(())
    }

    pub(crate) fn give_font_key(
        &self,
        process: ScriptEventLoopId,
        key: FontKey,
    ) -> Result<(), Refused> {
        let mut rules = self.lock();
        let fonts = &mut rules.process(process)?.fonts;
        ensure(fonts.len() < MOST_FONTS, TOO_MANY)?;
        fonts.entry(key).or_default();
        Ok(())
    }

    pub(crate) fn give_font_instance_key(
        &self,
        process: ScriptEventLoopId,
        key: FontInstanceKey,
    ) -> Result<(), Refused> {
        let mut rules = self.lock();
        let instances = &mut rules.process(process)?.font_instances;
        ensure(instances.len() < MOST_FONTS, TOO_MANY)?;
        instances.entry(key).or_insert(FontInstance::Given);
        Ok(())
    }

    fn start_canvas_waits(&self) -> Result<(), Refused> {
        let mut rules = self.lock();
        if rules.canvas_waits.is_some() {
            return Ok(());
        }
        let (sender, receiver) = unbounded();
        let weak = Arc::downgrade(&self.rules);
        let paint = self.paint.clone();
        thread::Builder::new()
            .name("CanvasWaits".to_owned())
            .spawn(move || end_canvas_waits(&receiver, &weak, &paint))
            .map_err(|_| NO_CHANNEL)?;
        rules.canvas_waits = Some(sender);
        Ok(())
    }
}

/// Every wait has the same length, so they end in the order they started in.
fn end_canvas_waits(
    receiver: &Receiver<CanvasWait>,
    rules: &Weak<Mutex<Rules>>,
    paint: &PaintProxy,
) {
    while let Ok(wait) = receiver.recv() {
        thread::sleep(LONGEST_CANVAS_WAIT.saturating_sub(wait.since.elapsed()));
        let Some(rules) = rules.upgrade() else {
            return;
        };
        let mut rules = rules.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(message) = rules.end_canvas_wait(&wait) {
            warn!("A page took too long to draw a canvas");
            paint.send(message);
        }
    }
}

/// Reads the messages of one process.
struct Checkpoint {
    process: ScriptEventLoopId,
    rules: PaintRules,
    unhandled_messages: usize,
    unhandled_bytes: usize,
}

impl Checkpoint {
    fn run(mut self, messages: GenericReceiver<PaintMessage>) {
        loop {
            match messages.recv() {
                Ok(message) => {
                    let name: &'static str = (&message).into();
                    if let Err(reason) = self.handle(message) {
                        error!("Refused {name} from a page process: {reason}");
                    }
                    self.wait_if_far_ahead();
                }
                Err(ReceiveError::Disconnected) => return,
                Err(error) => warn!("Bad message from a page process: {error}"),
            }
        }
    }

    fn handle(&mut self, message: PaintMessage) -> Result<(), Refused> {
        match message {
            PaintMessage::SendDisplayList {
                webview_id,
                display_list_descriptor,
                display_list_info_receiver,
                display_list_data_receiver,
            } => {
                const CUT_OFF: Refused = "a display list never came";
                let info = display_list_info_receiver.recv().map_err(|_| CUT_OFF)?;
                let data = display_list_data_receiver.recv().map_err(|_| CUT_OFF)?;
                let payload = DisplayListPayload {
                    items_data: data.items_data,
                    spatial_tree: data.spatial_tree,
                };
                let list = BuiltDisplayList::from_data(payload, display_list_descriptor);
                self.display_list(webview_id, info, list)
            }
            PaintMessage::GenerateImageKey(tab, answer) => {
                ensure(self.rules.lock().has_page_in(self.process, tab), OTHER_TAB)?;
                let (sender, receiver) = generic_channel::channel().ok_or(NO_CHANNEL)?;
                self.rules
                    .paint
                    .send(PaintMessage::GenerateImageKey(tab, sender));
                let key = receiver.recv().map_err(|_| NO_CHANNEL)?;
                self.rules
                    .lock()
                    .process(self.process)?
                    .give_image_key(key)?;
                let _ = answer.send(key);
                Ok(())
            }
            PaintMessage::AddFont(painter, key, data, index) => {
                self.add_font(painter, key, &data, index)
            }
            message => {
                if matches!(message, PaintMessage::DelayNewFrameForCanvas(..)) {
                    self.rules.start_canvas_waits()?;
                }
                let mut rules = self.rules.lock();
                let messages = rules.check(self.process, message)?;
                self.rules.send_all(&rules, messages);
                Ok(())
            }
        }
    }

    fn add_font(
        &mut self,
        painter: PainterId,
        key: FontKey,
        data: &GenericSharedMemory,
        index: u32,
    ) -> Result<(), Refused> {
        ensure(PainterId::from(key) == painter && index == 0, OTHER_FONT)?;
        {
            let mut rules = self.rules.lock();
            let process = rules.process(self.process)?;
            ensure(
                process.fonts.get(&key).is_some_and(Option::is_none)
                    && !process.leaving_fonts.contains(&key),
                OTHER_FONT,
            )?;
            ensure(process.bytes + data.len() as u64 <= MOST_BYTES, TOO_MANY)?;
        }
        let font = font_messages::clean_web_font(data)?;

        let mut rules = self.rules.lock();
        let process = rules.process(self.process)?;
        let bytes = font.len() as u64;
        process.fonts.insert(key, Some(bytes));
        process.bytes += bytes;
        let message = PaintMessage::AddFont(painter, key, Arc::new(font), 0);
        self.rules.send_all(&rules, vec![message]);
        Ok(())
    }

    fn display_list(
        &mut self,
        tab: WebViewId,
        mut info: PaintDisplayListInfo,
        list: BuiltDisplayList,
    ) -> Result<(), Refused> {
        let drawing = display_lists::check(&info, &list)?;
        self.settle_fonts(tab, &drawing)?;
        self.unhandled_bytes += list.size_in_bytes();

        // `Paint` waits for these as soon as it gets the message, so nothing here may depend on
        // the page any more.
        let (info_sender, display_list_info_receiver) =
            generic_channel::channel().ok_or(NO_CHANNEL)?;
        let (data_sender, display_list_data_receiver) =
            generic_channel::channel().ok_or(NO_CHANNEL)?;
        let (payload, display_list_descriptor) = list.into_data();
        {
            let mut rules = self.rules.lock();
            let around = rules.check_display_list(self.process, tab, &mut info, drawing)?;
            self.rules.send_all(&rules, around.before);
            let message = PaintMessage::SendDisplayList {
                webview_id: tab,
                display_list_descriptor,
                display_list_info_receiver,
                display_list_data_receiver,
            };
            self.rules.send_all(&rules, vec![message]);
            self.rules.send_all(&rules, around.after);
        }
        let _ = info_sender.send(info);
        let _ = data_sender.send(paint_api::SerializableDisplayListPayload {
            items_data: payload.items_data,
            spatial_tree: payload.spatial_tree,
        });
        Ok(())
    }

    /// The browser hears of new system fonts on another channel. Before a page draws with them,
    /// this waits until they have arrived.
    fn settle_fonts(&mut self, tab: WebViewId, drawing: &Drawing) -> Result<(), Refused> {
        let mut unsettled = Vec::new();
        {
            let mut rules = self.rules.lock();
            ensure(rules.has_page_in(self.process, tab), OTHER_TAB)?;
            let instances = &rules.process(self.process)?.font_instances;
            unsettled.extend(drawing.fonts.iter().filter(|key| {
                let instance = instances.get(key);
                matches!(instance, Some(FontInstance::System { is_settled: false }))
            }));
        }
        if unsettled.is_empty() {
            return Ok(());
        }
        // The font service uses this channel too. An answer means that all before it is there.
        self.rules
            .paint
            .cross_process_paint_api
            .generate_image_key_blocking(tab)
            .ok_or(NO_CHANNEL)?;
        let mut rules = self.rules.lock();
        let instances = &mut rules.process(self.process)?.font_instances;
        for key in unsettled {
            instances.insert(key, FontInstance::System { is_settled: true });
        }
        Ok(())
    }

    fn wait_if_far_ahead(&mut self) {
        self.unhandled_messages += 1;
        if self.unhandled_messages < MOST_UNHANDLED_MESSAGES
            && self.unhandled_bytes < MOST_UNHANDLED_BYTES
        {
            return;
        }
        self.unhandled_messages = 0;
        self.unhandled_bytes = 0;
        let (sender, receiver): (GenericSender<_>, _) = match generic_channel::channel() {
            Some(channel) => channel,
            None => return,
        };
        // Asks for no fonts at all, just to get an answer.
        let painter = PainterId::from(IdNamespace(u32::MAX));
        self.rules
            .paint
            .send(PaintMessage::GenerateFontKeys(0, 0, sender, painter));
        let _ = receiver.recv();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use embedder_traits::EventLoopWaker;
    use servo_base::generic_channel::SendError;
    use servo_base::id::{Index, PipelineNamespace};
    use webrender_api::units::{DeviceIntSize, LayoutVector2D};
    use webrender_api::{
        AlphaType, ColorF, DisplayListBuilder, ExternalImageData, ExternalImageId,
        ExternalImageType, ExternalScrollId, GlyphInstance, ImageRendering,
        PipelineId as DrawnPageId,
    };

    use super::*;
    use crate::display_lists::tests::{build, common, info, plain, push_effect, rect};

    struct NoWaker;

    impl EventLoopWaker for NoWaker {
        fn clone_box(&self) -> Box<dyn EventLoopWaker> {
            Box::new(NoWaker)
        }
        fn wake(&self) {}
    }

    /// Two processes with a page each. The page of `b` is a frame in the page of `a`.
    struct Browser {
        rules: PaintRules,
        paint: Receiver<Result<PaintMessage, SendError>>,
        a: Checkpoint,
        b: Checkpoint,
        tab: WebViewId,
        page_a: PipelineId,
        page_b: PipelineId,
    }

    fn page(namespace: u32, index: u32) -> PipelineId {
        PipelineId {
            namespace_id: PipelineNamespaceId(namespace),
            index: Index::new(index).unwrap(),
        }
    }

    fn checkpoint(rules: &PaintRules, namespace: u32) -> Checkpoint {
        let process = ScriptEventLoopId::new();
        rules.lock().processes.insert(process, Process::default());
        rules.add_namespace(PipelineNamespaceId(namespace), process);
        Checkpoint {
            process,
            rules: rules.clone(),
            unhandled_messages: 0,
            unhandled_bytes: 0,
        }
    }

    /// The rules, and what they pass on.
    pub(crate) fn rules() -> (PaintRules, Receiver<Result<PaintMessage, SendError>>) {
        let (sender, paint) = unbounded();
        // Only the answer for the font keys of `settle_fonts` is needed.
        let answers = |message| {
            if let PaintMessage::GenerateImageKey(tab, answer) = message {
                let _ = answer.send(ImageKey::new(PainterId::from(tab).into(), 1000));
            }
        };
        let cross_process_paint_api =
            CrossProcessPaintApi::dummy_with_callback(Some(Box::new(answers)));
        let rules = PaintRules::new(PaintProxy {
            sender,
            cross_process_paint_api,
            event_loop_waker: Box::new(NoWaker),
        });
        (rules, paint)
    }

    impl Browser {
        fn new() -> Self {
            let (rules, paint) = rules();
            let (a, b) = (checkpoint(&rules, 101), checkpoint(&rules, 102));
            let tab = WebViewId::mock_for_testing(servo_base::id::TEST_BROWSING_CONTEXT_ID);
            // The constellation makes these ids.
            let (page_a, page_b) = (page(1, 1), page(1, 2));
            rules.page_opened(page_a, a.process, tab, None);
            rules.page_opened(page_b, b.process, tab, Some(page_a));
            Self {
                rules,
                paint,
                a,
                b,
                tab,
                page_a,
                page_b,
            }
        }

        fn painter(&self) -> PainterId {
            self.tab.into()
        }

        /// What the browser would get, by name.
        fn sent(&self) -> Vec<&'static str> {
            let messages = self.paint.try_iter().flatten();
            messages.map(|message| (&message).into()).collect()
        }

        fn image_key(&self, process: &Checkpoint, number: u32) -> ImageKey {
            let key = ImageKey::new(self.painter().into(), number);
            assert!(self.rules.give_image_keys(process.process, &[key]));
            key
        }

        /// A web font of this process that is ready to be drawn with.
        fn web_font(&mut self, of_b: bool, number: u32) -> (FontKey, FontInstanceKey) {
            let font = FontKey::new(self.painter().into(), number);
            let instance = FontInstanceKey::new(self.painter().into(), number);
            let painter = self.painter();
            let checkpoint = if of_b { &mut self.b } else { &mut self.a };
            let process = checkpoint.process;
            self.rules.give_font_key(process, font).unwrap();
            self.rules
                .give_font_instance_key(process, instance)
                .unwrap();
            checkpoint
                .handle(PaintMessage::AddFont(painter, font, web_font_data(), 0))
                .unwrap();
            checkpoint
                .handle(add_instance(painter, instance, font))
                .unwrap();
            (font, instance)
        }

        fn draw(
            &mut self,
            of_b: bool,
            page: PipelineId,
            draw: impl FnOnce(&mut DisplayListBuilder, DrawnPageId),
        ) -> Result<(), Refused> {
            let id = DrawnPageId::from(page);
            let list = build(id, |builder| draw(builder, id));
            let checkpoint = if of_b { &mut self.b } else { &mut self.a };
            checkpoint.display_list(self.tab, info(id), list)
        }
    }

    /// A tab in another window. Can only be called once in each test.
    fn new_tab() -> WebViewId {
        PipelineNamespace::install(PipelineNamespaceId(50));
        WebViewId::new(PainterId::next())
    }

    fn show_frame(builder: &mut DisplayListBuilder, outer: DrawnPageId, frame: PipelineId) {
        builder.push_iframe(rect(), rect(), &plain(outer), frame.into(), true);
    }

    fn show_image(builder: &mut DisplayListBuilder, page: DrawnPageId, key: ImageKey) {
        builder.push_image(
            &common(page),
            rect(),
            ImageRendering::Auto,
            AlphaType::PremultipliedAlpha,
            key,
            ColorF::WHITE,
        );
    }

    fn show_text(builder: &mut DisplayListBuilder, page: DrawnPageId, font: FontInstanceKey) {
        let glyph = GlyphInstance::default();
        builder.push_text(&common(page), rect(), &[glyph], font, ColorF::BLACK, None);
    }

    fn add_instance(painter: PainterId, key: FontInstanceKey, font: FontKey) -> PaintMessage {
        let (flags, options) = (Default::default(), Default::default());
        PaintMessage::AddFontInstance(painter, key, font, 16.0, flags, options, vec![])
    }

    /// Any font of the system will do, because this is only about the keys.
    fn web_font_data() -> Arc<GenericSharedMemory> {
        Arc::new(GenericSharedMemory::from_bytes(font_messages::tests::FONT))
    }

    fn pixels(width: i32, height: i32, bytes: usize) -> (ImageDescriptor, SerializableImageData) {
        let flags = ImageDescriptorFlags::empty();
        (
            ImageDescriptor::new(width, height, ImageFormat::BGRA8, flags),
            SerializableImageData::Raw(GenericSharedMemory::from_byte(0, bytes)),
        )
    }

    fn copy(data: &SerializableImageData) -> SerializableImageData {
        let SerializableImageData::Raw(data) = data else {
            panic!("no pixels");
        };
        SerializableImageData::Raw(GenericSharedMemory::from_bytes(data))
    }

    fn update(painter: PainterId, update: ImageUpdate) -> PaintMessage {
        PaintMessage::UpdateImages(painter, std::iter::once(update).collect())
    }

    #[test]
    fn a_page_only_draws_itself() {
        let mut browser = Browser::new();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        assert_eq!(browser.draw(false, page_a, |_, _| {}), Ok(()));
        assert_eq!(browser.draw(true, page_b, |_, _| {}), Ok(()));
        assert_eq!(browser.sent(), ["SendDisplayList", "SendDisplayList"]);
        assert_eq!(browser.draw(false, page_b, |_, _| {}), Err(OTHER_PAGE));
        assert_eq!(browser.draw(true, page_a, |_, _| {}), Err(OTHER_PAGE));
        // An id that nobody has, and one that only the other process can make.
        assert_eq!(browser.draw(false, page(1, 9), |_, _| {}), Err(OTHER_PAGE));
        assert_eq!(
            browser.draw(false, page(102, 1), |_, _| {}),
            Err(OTHER_PAGE)
        );
        assert!(browser.sent().is_empty());
    }

    #[test]
    fn messages_are_about_own_pages_and_tabs() {
        let browser = Browser::new();
        let (tab, page_a, page_b) = (browser.tab, browser.page_a, browser.page_b);
        let other_tab = new_tab();
        let delta = LayoutVector2D::new(1.0, 1.0);
        let messages = |tab: WebViewId, page: PipelineId| {
            let id = DrawnPageId::from(page);
            let epoch = Epoch(3);
            [
                PaintMessage::SendInitialTransaction(tab, id),
                PaintMessage::UpdateEpoch {
                    webview_id: tab,
                    pipeline_id: page,
                    epoch,
                },
                PaintMessage::ScrollNodeByDelta(tab, id, delta, ExternalScrollId(0, id)),
                PaintMessage::GenerateImageKeysForPipeline(tab, page),
                PaintMessage::PipelineExited(tab, page, PipelineExitSource::Script),
            ]
        };
        let mut rules = browser.rules.lock();
        for message in messages(tab, page_b) {
            assert_eq!(
                rules.check(browser.a.process, message).err(),
                Some(OTHER_PAGE)
            );
        }
        for message in messages(other_tab, page_a) {
            assert_eq!(
                rules.check(browser.a.process, message).err(),
                Some(OTHER_PAGE)
            );
        }
        for message in messages(tab, page_a) {
            assert!(rules.check(browser.a.process, message).is_ok());
        }

        // Only the page of the whole tab scrolls the tab.
        let scroll = || PaintMessage::ScrollViewportByDelta(tab, delta);
        assert!(rules.check(browser.a.process, scroll()).is_ok());
        assert_eq!(
            rules.check(browser.b.process, scroll()).err(),
            Some(OTHER_TAB)
        );
        let endless = LayoutVector2D::new(f32::NAN, 0.0);
        let scroll = PaintMessage::ScrollViewportByDelta(tab, endless);
        assert_eq!(
            rules.check(browser.a.process, scroll).err(),
            Some(NOT_A_NUMBER)
        );

        let painters = vec![other_tab.into(), tab.into()];
        let frame = PaintMessage::GenerateFrame(painters);
        let passed = rules.check(browser.b.process, frame).unwrap();
        let [PaintMessage::GenerateFrame(painters)] = passed.as_slice() else {
            panic!("no frame");
        };
        assert_eq!(*painters, [PainterId::from(tab)]);
        let frame = PaintMessage::GenerateFrame(vec![other_tab.into()]);
        assert_eq!(rules.check(browser.b.process, frame).err(), Some(OTHER_TAB));
    }

    #[test]
    fn some_messages_are_only_for_the_browser() {
        let browser = Browser::new();
        let (tab, page) = (browser.tab, browser.page_a);
        let painter = browser.painter();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        let mut rules = browser.rules.lock();
        for message in [
            PaintMessage::SetThrottled(tab, page, true),
            PaintMessage::NewWebRenderFrameReady(painter, webrender_api::DocumentId::INVALID, true),
            PaintMessage::GenerateFontKeys(1, 1, sender, painter),
            PaintMessage::ScreenshotReadinessReponse(tab, Default::default()),
            PaintMessage::PipelineExited(tab, page, PipelineExitSource::Constellation),
            PaintMessage::PipelineExited(tab, page, PipelineExitSource::all()),
        ] {
            assert_eq!(
                rules.check(browser.a.process, message).err(),
                Some(BROWSER_ONLY)
            );
        }
    }

    #[test]
    fn frames_show_only_their_own_pages() {
        let mut browser = Browser::new();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        let shows = |frame| {
            move |builder: &mut DisplayListBuilder, id| {
                show_frame(builder, id, frame);
            }
        };
        assert_eq!(browser.draw(false, page_a, shows(page_b)), Ok(()));
        // The frame can't show the page around it, itself, or a page it isn't around.
        assert_eq!(browser.draw(true, page_b, shows(page_a)), Err(OTHER_FRAME));
        assert_eq!(browser.draw(true, page_b, shows(page_b)), Err(OTHER_FRAME));
        let other = page(1, 3);
        browser
            .rules
            .page_opened(other, browser.a.process, browser.tab, None);
        assert_eq!(browser.draw(true, page_b, shows(other)), Err(OTHER_FRAME));
        assert_eq!(browser.draw(false, other, shows(page_b)), Err(OTHER_FRAME));
        assert_eq!(
            browser.draw(true, page_b, shows(page(1, 99))),
            Err(OTHER_FRAME)
        );
        let result = browser.draw(false, page_a, |builder, id| {
            show_frame(builder, id, page_b);
            show_frame(builder, id, page_b);
        });
        assert_eq!(result, Err(OTHER_FRAME));

        // The last display list can still show a frame that has just closed.
        browser.rules.page_closed(page_b, PipelineExitSource::all());
        assert_eq!(browser.draw(false, page_a, shows(page_b)), Ok(()));
        assert_eq!(browser.draw(false, other, shows(page_b)), Err(OTHER_FRAME));
    }

    #[test]
    fn positions_of_other_pages_are_left_out() {
        let mut browser = Browser::new();
        let id = DrawnPageId::from(browser.page_a);
        let mut info = info(id);
        let place = (info.root_scroll_node_id, rect());
        for frame in [browser.page_b, page(1, 99), page(102, 1), page(101, 1)] {
            info.iframes.insert(frame.into(), place);
        }
        info.iframes.insert(DrawnPageId(101, 0), place);
        let list = build(id, |_| {});
        assert_eq!(browser.a.display_list(browser.tab, info, list), Ok(()));
        let message = browser.paint.try_iter().next();
        let Some(Ok(PaintMessage::SendDisplayList {
            display_list_info_receiver,
            ..
        })) = message
        else {
            panic!("no display list");
        };
        let iframes = display_list_info_receiver.recv().unwrap().iframes;
        let left: HashSet<_> = iframes.into_keys().collect();
        let expected = [browser.page_b.into(), page(101, 1).into()];
        assert_eq!(left, HashSet::from(expected));
    }

    #[test]
    fn a_new_frame_is_drawn_before_the_constellation_knows_it() {
        let mut browser = Browser::new();
        let page_a = browser.page_a;
        let (outer, inner) = (page(101, 1), page(101, 2));
        assert_eq!(browser.draw(false, outer, |_, _| {}), Ok(()));
        let result = browser.draw(false, page_a, |builder, id| show_frame(builder, id, outer));
        assert_eq!(result, Ok(()));
        // They can't show each other in a circle.
        let result = browser.draw(false, outer, |builder, id| show_frame(builder, id, inner));
        assert_eq!(result, Ok(()));
        let result = browser.draw(false, inner, |builder, id| show_frame(builder, id, outer));
        assert_eq!(result, Err(OTHER_FRAME));

        // The constellation puts the frame in another process.
        let (a, b, tab) = (browser.a.process, browser.b.process, browser.tab);
        browser.rules.page_opened(inner, b, tab, Some(outer));
        assert_eq!(browser.draw(false, inner, |_, _| {}), Err(OTHER_PAGE));
        assert_eq!(browser.draw(true, inner, |_, _| {}), Ok(()));
        browser.rules.page_opened(outer, a, tab, Some(page_a));
        assert_eq!(browser.draw(false, outer, |_, _| {}), Ok(()));

        // Not in a tab that the process has no page in.
        browser.tab = new_tab();
        assert_eq!(browser.draw(false, page(101, 3), |_, _| {}), Err(OTHER_TAB));
    }

    #[test]
    fn a_closed_page_stays_closed() {
        let mut browser = Browser::new();
        let (tab, page_a) = (browser.tab, browser.page_a);
        let exit = || PaintMessage::PipelineExited(tab, page_a, PipelineExitSource::Script);
        assert_eq!(browser.b.handle(exit()), Err(OTHER_PAGE));
        assert_eq!(browser.a.handle(exit()), Ok(()));
        assert_eq!(browser.a.handle(exit()), Ok(()));
        assert_eq!(browser.sent(), ["PipelineExited"]);
        assert!(browser.draw(false, page_a, |_, _| {}).is_err());
        browser
            .rules
            .page_closed(page_a, PipelineExitSource::Constellation);
        assert!(!browser.rules.lock().pages.contains_key(&page_a));
        assert!(browser.draw(false, page_a, |_, _| {}).is_err());
    }

    #[test]
    fn frames_in_frames_have_a_limit() {
        let mut browser = Browser::new();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        let deep = |count: usize, frame: Option<PipelineId>| {
            move |builder: &mut DisplayListBuilder, id| {
                for _ in 0..count {
                    push_effect(builder, id);
                }
                if let Some(frame) = frame {
                    show_frame(builder, id, frame);
                }
                for _ in 0..count {
                    builder.pop_stacking_context();
                }
            }
        };
        assert_eq!(browser.draw(false, page_a, deep(300, Some(page_b))), Ok(()));
        assert_eq!(browser.draw(true, page_b, deep(199, None)), Ok(()));
        assert!(browser.draw(true, page_b, deep(200, None)).is_err());
        browser.sent();

        // A deep frame can't keep the page around it from being drawn.
        assert_eq!(browser.draw(false, page_a, deep(310, Some(page_b))), Ok(()));
        assert_eq!(
            browser.sent(),
            ["SendInitialTransaction", "SendDisplayList"]
        );
    }

    #[test]
    fn images_belong_to_a_process() {
        let mut browser = Browser::new();
        let painter = browser.painter();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        let key = browser.image_key(&browser.a, 1);
        let (descriptor, data) = pixels(2, 2, 16);
        let add = |key, descriptor, data| {
            update(painter, ImageUpdate::AddImage(key, descriptor, data, false))
        };
        assert_eq!(
            browser.b.handle(add(key, descriptor, copy(&data))),
            Err(OTHER_IMAGE)
        );
        assert_eq!(browser.a.handle(add(key, descriptor, copy(&data))), Ok(()));
        assert!(browser.a.handle(add(key, descriptor, copy(&data))).is_err());
        let change = || ImageUpdate::UpdateImage(key, descriptor, copy(&data), None);
        assert_eq!(browser.a.handle(update(painter, change())), Ok(()));
        assert_eq!(
            browser.b.handle(update(painter, change())),
            Err(OTHER_IMAGE)
        );
        let delete = || update(painter, ImageUpdate::DeleteImage(key));
        assert_eq!(browser.b.handle(delete()), Err(OTHER_IMAGE));

        let shows = |key| move |builder: &mut DisplayListBuilder, id| show_image(builder, id, key);
        assert_eq!(browser.draw(false, page_a, shows(key)), Ok(()));
        assert_eq!(browser.draw(true, page_b, shows(key)), Err(OTHER_IMAGE));
        // It can't wait for the next key that someone gets either.
        let next = ImageKey::new(painter.into(), 2);
        assert_eq!(browser.draw(false, page_a, shows(next)), Err(OTHER_IMAGE));

        // Pages don't always draw again when an image goes.
        assert_eq!(browser.a.handle(delete()), Ok(()));
        assert_eq!(browser.draw(false, page_a, shows(key)), Ok(()));
        assert_eq!(
            browser.a.handle(update(painter, change())),
            Err(OTHER_IMAGE)
        );

        // The good ones of several are passed on.
        browser.sent();
        let own = browser.image_key(&browser.a, 3);
        let updates = [
            ImageUpdate::DeleteImage(next),
            ImageUpdate::AddImage(own, descriptor, copy(&data), false),
        ];
        let message = PaintMessage::UpdateImages(painter, updates.into_iter().collect());
        assert_eq!(browser.a.handle(message), Ok(()));
        let Some(Ok(PaintMessage::UpdateImages(_, updates))) = browser.paint.try_iter().next()
        else {
            panic!("no update");
        };
        assert_eq!(updates.len(), 1);
    }

    #[test]
    fn image_sizes_fit() {
        let (good, data) = pixels(4, 4, 64);
        assert_eq!(check_image(&good, &data), Ok(64));
        let bad = |change: fn(&mut ImageDescriptor)| {
            let mut descriptor = good;
            change(&mut descriptor);
            assert!(check_image(&descriptor, &data).is_err());
        };
        bad(|image| image.size = DeviceIntSize::new(5, 4));
        bad(|image| image.size = DeviceIntSize::new(0, 4));
        bad(|image| image.size = DeviceIntSize::new(-4, -4));
        bad(|image| image.size = DeviceIntSize::new(i32::MAX, i32::MAX));
        bad(|image| image.offset = 1);
        bad(|image| image.offset = -1);
        bad(|image| image.stride = Some(15));
        bad(|image| image.stride = Some(17));
        bad(|image| image.stride = Some(-16));
        bad(|image| image.stride = Some(i32::MAX));
        bad(|image| image.format = ImageFormat::RGBAF32);
        let external = SerializableImageData::External(ExternalImageData {
            id: ExternalImageId(1),
            channel_index: 0,
            image_type: ExternalImageType::Buffer,
            normalized_uvs: false,
        });
        assert_eq!(check_image(&good, &external), Err(BROWSER_ONLY));
    }

    #[test]
    fn animated_images_stay_in_their_data() {
        let mut browser = Browser::new();
        let painter = browser.painter();
        let key = browser.image_key(&browser.a, 1);
        let still = browser.image_key(&browser.a, 2);
        let (descriptor, data) = pixels(2, 2, 32);
        for (key, is_animated) in [(key, true), (still, false)] {
            let image = ImageUpdate::AddImage(key, descriptor, copy(&data), is_animated);
            assert_eq!(browser.a.handle(update(painter, image)), Ok(()));
        }
        let mut next = descriptor;
        next.offset = 16;
        let mut show = |key, descriptor| {
            let frame = ImageUpdate::UpdateImageForAnimation(key, descriptor);
            browser.a.handle(update(painter, frame))
        };
        assert_eq!(show(key, next), Ok(()));
        assert_eq!(show(still, next), Err(OTHER_IMAGE));
        next.offset = 17;
        assert!(show(key, next).is_err());
    }

    #[test]
    fn a_window_does_not_wait_forever_for_a_canvas() {
        let browser = Browser::new();
        let process = browser.a.process;
        let (own, given) = (
            browser.image_key(&browser.a, 1),
            browser.image_key(&browser.a, 2),
        );
        let other = browser.image_key(&browser.b, 3);
        let (descriptor, data) = pixels(2, 2, 16);
        let (sender, waits) = unbounded();
        let mut rules = browser.rules.lock();
        rules.canvas_waits = Some(sender);
        let change = |rules: &mut Rules, change| {
            let message = update(browser.painter(), change);
            assert!(rules.check(process, message).is_ok());
        };
        let add = ImageUpdate::AddImage(own, descriptor, copy(&data), false);
        change(&mut rules, add);

        let delay = |rules: &mut Rules, epoch, keys: &[ImageKey]| {
            let keys = keys.to_vec();
            let (tab, page) = (browser.tab, browser.page_a);
            let message = PaintMessage::DelayNewFrameForCanvas(tab, page, Epoch(epoch), keys);
            rules.check(process, message).map(|messages| {
                let [PaintMessage::DelayNewFrameForCanvas(.., keys)] = messages.as_slice() else {
                    panic!("no delay");
                };
                keys.clone()
            })
        };
        assert_eq!(delay(&mut rules, 5, &[other]), Err(OTHER_IMAGE));
        assert_eq!(
            delay(&mut rules, 5, &[own, other, given]),
            Ok(vec![own, given])
        );
        let (first, second) = (waits.try_recv().unwrap(), waits.try_recv().unwrap());

        // The canvas was drawn in time, and is drawn again.
        let drawn = ImageUpdate::UpdateImage(own, descriptor, data, Some(Epoch(5)));
        change(&mut rules, drawn);
        assert!(rules.end_canvas_wait(&first).is_none());
        thread::sleep(Duration::from_millis(2));
        assert_eq!(delay(&mut rules, 6, &[own]), Ok(vec![own]));
        assert!(rules.end_canvas_wait(&first).is_none());

        let end = |rules: &mut Rules, wait: &CanvasWait| {
            let Some(PaintMessage::UpdateImages(_, updates)) = rules.end_canvas_wait(wait) else {
                panic!("nothing ends the wait");
            };
            updates.into_iter().next().unwrap()
        };
        let update = end(&mut rules, &waits.try_recv().unwrap());
        assert!(
            matches!(update, ImageUpdate::UpdateImage(key, _, _, Some(Epoch(6))) if key == own)
        );
        let update = end(&mut rules, &second);
        assert!(matches!(update, ImageUpdate::DeleteImage(key) if key == given));
        assert!(rules.end_canvas_wait(&second).is_none());
    }

    #[test]
    fn fonts_belong_to_a_process() {
        let mut browser = Browser::new();
        let painter = browser.painter();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        let (font, instance) = browser.web_font(false, 1);
        let shows = |key| move |builder: &mut DisplayListBuilder, id| show_text(builder, id, key);
        assert_eq!(browser.draw(false, page_a, shows(instance)), Ok(()));
        assert_eq!(browser.draw(true, page_b, shows(instance)), Err(OTHER_FONT));

        let process = browser.b.process;
        let own = FontInstanceKey::new(painter.into(), 2);
        browser.rules.give_font_instance_key(process, own).unwrap();
        // Not added yet.
        assert_eq!(browser.draw(true, page_b, shows(own)), Err(OTHER_FONT));
        let result = browser.b.handle(add_instance(painter, own, font));
        assert_eq!(result, Err(OTHER_FONT));
        let own_font = FontKey::new(painter.into(), 2);
        browser.rules.give_font_key(process, own_font).unwrap();
        // The font isn't there.
        let result = browser.b.handle(add_instance(painter, own, own_font));
        assert_eq!(result, Err(OTHER_FONT));
        let mut add = |data: &[u8], index| {
            let data = Arc::new(GenericSharedMemory::from_bytes(data));
            browser
                .b
                .handle(PaintMessage::AddFont(painter, own_font, data, index))
        };
        assert!(add(b"not a font", 0).is_err());
        assert!(add(font_messages::tests::FONT, 1).is_err());
        assert_eq!(add(font_messages::tests::FONT, 0), Ok(()));
        assert!(add(font_messages::tests::FONT, 0).is_err());
        let result = browser.b.handle(add_instance(painter, own, own_font));
        assert_eq!(result, Ok(()));
        assert_eq!(browser.draw(true, page_b, shows(own)), Ok(()));

        browser.sent();
        let remove = PaintMessage::RemoveFonts(painter, vec![font], vec![instance]);
        assert_eq!(browser.b.handle(remove), Ok(()));
        assert!(browser.sent().is_empty());
    }

    #[test]
    fn fonts_stay_while_a_page_draws_with_them() {
        let mut browser = Browser::new();
        let painter = browser.painter();
        let (tab, page_b) = (browser.tab, browser.page_b);
        let shows = |key| move |builder: &mut DisplayListBuilder, id| show_text(builder, id, key);
        let (font, instance) = browser.web_font(true, 1);
        browser.draw(true, page_b, shows(instance)).unwrap();
        browser.sent();
        let remove = PaintMessage::RemoveFonts(painter, vec![font], vec![instance]);
        assert_eq!(browser.b.handle(remove), Ok(()));
        assert!(browser.sent().is_empty());
        browser.draw(true, page_b, |_, _| {}).unwrap();
        assert_eq!(browser.sent(), ["SendDisplayList", "RemoveFonts"]);
        let result = browser.draw(true, page_b, shows(instance));
        assert_eq!(result, Err(OTHER_FONT));

        // The page closes.
        let (font, instance) = browser.web_font(true, 2);
        browser.draw(true, page_b, shows(instance)).unwrap();
        browser.sent();
        let exit = PaintMessage::PipelineExited(tab, page_b, PipelineExitSource::Script);
        browser.b.handle(exit).unwrap();
        let remove = PaintMessage::RemoveFonts(painter, vec![font], vec![instance]);
        browser.b.handle(remove).unwrap();
        assert_eq!(browser.sent(), ["PipelineExited"]);
        browser
            .rules
            .page_closed(page_b, PipelineExitSource::Constellation);
        let messages = browser.sent();
        let expected = ["SendInitialTransaction", "PipelineExited", "RemoveFonts"];
        assert_eq!(messages, expected);
    }

    #[test]
    fn an_ended_process_leaves_nothing() {
        let mut browser = Browser::new();
        let (page_a, page_b, painter) = (browser.page_a, browser.page_b, browser.painter());
        let (_, instance) = browser.web_font(true, 1);
        let key = browser.image_key(&browser.b, 1);
        let shows = |key| move |builder: &mut DisplayListBuilder, id| show_text(builder, id, key);
        browser.draw(true, page_b, shows(instance)).unwrap();
        browser.draw(true, page(102, 1), |_, _| {}).unwrap();
        browser.sent();
        browser.rules.keep_only(&HashSet::from([browser.a.process]));
        let sent = browser.sent();
        let count = |name| sent.iter().filter(|message| **message == name).count();
        assert_eq!(count("PipelineExited"), 3);
        assert_eq!(count("RemoveFonts"), 1);
        assert_eq!(count("UpdateImages"), 1);
        assert_eq!(sent.last(), Some(&"UpdateImages"));
        {
            let rules = browser.rules.lock();
            assert_eq!(rules.pages.len(), 1);
            assert_eq!(rules.processes.len(), 1);
            assert_eq!(rules.namespaces.len(), 1);
        }
        assert!(browser.draw(true, page_b, |_, _| {}).is_err());
        let delete = update(painter, ImageUpdate::DeleteImage(key));
        assert_eq!(browser.b.handle(delete), Ok(()));
        assert!(browser.sent().is_empty());
        assert_eq!(browser.draw(false, page_a, |_, _| {}), Ok(()));
    }

    #[test]
    fn system_fonts_are_for_who_asked() {
        let mut browser = Browser::new();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        let key = FontInstanceKey::new(browser.painter().into(), 7);
        let shows = |key| move |builder: &mut DisplayListBuilder, id| show_text(builder, id, key);
        assert_eq!(browser.draw(false, page_a, shows(key)), Err(OTHER_FONT));
        browser
            .rules
            .give_system_font_instance(browser.a.process, key)
            .unwrap();
        assert_eq!(browser.draw(false, page_a, shows(key)), Ok(()));
        assert_eq!(browser.draw(true, page_b, shows(key)), Err(OTHER_FONT));
        // The font service has its own list of these, and shares them.
        browser.sent();
        let remove = PaintMessage::RemoveFonts(browser.painter(), vec![], vec![key]);
        assert_eq!(browser.a.handle(remove), Ok(()));
        assert!(browser.sent().is_empty());
    }

    #[test]
    fn keys_come_from_the_browser() {
        let mut browser = Browser::new();
        let (tab, painter) = (browser.tab, browser.painter());
        let real = ImageKey::new(painter.into(), 5);
        let paint = browser.paint.clone();
        let answers = thread::spawn(move || match paint.recv() {
            Ok(Ok(PaintMessage::GenerateImageKey(_, answer))) => answer.send(real).is_ok(),
            _ => false,
        });
        let (sender, receiver) = generic_channel::channel().unwrap();
        let ask = PaintMessage::GenerateImageKey(tab, sender);
        assert_eq!(browser.a.handle(ask), Ok(()));
        assert!(answers.join().unwrap());
        assert_eq!(receiver.recv().unwrap(), real);
        assert!(browser.rules.lock().processes[&browser.a.process].has_or_had_image(&real));

        let (sender, _receiver) = generic_channel::channel().unwrap();
        let other_tab = new_tab();
        let ask = PaintMessage::GenerateImageKey(other_tab, sender);
        assert_eq!(browser.a.handle(ask), Err(OTHER_TAB));
    }

    #[test]
    fn the_channels_work() {
        let browser = Browser::new();
        let process = browser.a.process;
        let api = browser.rules.start(process, &Site::default()).unwrap();
        browser
            .rules
            .page_opened(page(1, 7), process, browser.tab, None);
        api.generate_frame(vec![browser.painter()]);
        api.generate_frame(vec![PainterId::next()]);
        api.update_epoch(browser.tab, page(1, 7), Epoch(1));
        let mut names = Vec::new();
        while names.len() < 2 {
            let message = browser.paint.recv_timeout(Duration::from_secs(5));
            names.push(<&'static str>::from(&message.unwrap().unwrap()));
        }
        assert_eq!(names, ["GenerateFrame", "UpdateEpoch"]);
    }
}
