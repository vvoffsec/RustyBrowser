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
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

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
    self, GenericCallback, GenericReceiver, GenericSharedMemory, ReceiveError, SendError,
    TryReceiveError,
};
use servo_base::id::{PainterId, PipelineId, PipelineNamespaceId, ScriptEventLoopId, WebViewId};
use servo_config::pref;
use servo_url::Host;
use webrender_api::units::Au;
use webrender_api::{
    BuiltDisplayList, DisplayListPayload, FontInstanceFlags, FontInstanceKey,
    FontInstancePlatformOptions, FontKey, FontVariation, IdNamespace, ImageDescriptor,
    ImageDescriptorFlags, ImageFormat, ImageKey, NativeFontHandle,
};

use crate::display_lists::{self, Depth, Drawing, Moving, finite_vector, page_id};
use crate::font_messages;
use crate::site::Site;

pub(crate) type Refused = &'static str;

/// How many pages of a process the constellation may not know yet.
const MOST_EARLY_PAGES: usize = 5_000;
/// How many frames that have closed are remembered for the page around them. Its next display
/// list can still show them.
const MOST_CLOSED_FRAMES: usize = 64;
/// A page only waits for the first ones.
const MOST_WAITING_CANVASES: usize = 100;
const MOST_IMAGES: usize = 200_000;
const MOST_ENDED_IMAGES: usize = 100_000;
/// WebRender cuts large images into tiles of this many pixels on each side.
const SIDE_OF_TILE: i64 = 512;
const MOST_TILES: i64 = 2048;
const MOST_FONTS: usize = 20_000;
pub(crate) const MOST_FONT_VARIATIONS: usize = 100;
/// For the images and the web fonts of all processes together, by the memory of the computer. The
/// browser needs about three times that to draw them.
static MOST_BYTES: AtomicU64 = AtomicU64::new(1 << 30);

/// Has to be called before the constellation starts.
pub fn set_memory(bytes: u64) {
    MOST_BYTES.store((bytes / 8).clamp(256 << 20, 4 << 30), Ordering::Relaxed);
}

/// After this many messages, or a part of [`MOST_UNHANDLED_BYTES`], the window is asked to say when
/// it has handled them.
const MESSAGES_PER_BATCH: usize = 256;
/// A process waits once this many batches, or this many bytes of display lists, are unhandled, so
/// that it can't send them faster than the browser handles them. A page that has to wait notices
/// when the window is busy with other sites, so that must not happen to one that sends little.
const MOST_UNHANDLED_BATCHES: usize = 16;
const MOST_UNHANDLED_BYTES: usize = 16 << 20;
/// Going through a node takes about as long as handling this much of a display list.
const BYTES_FOR_EACH_NODE: usize = 64;
/// New images have many bytes, but they are quickly handled.
const IMAGE_BYTES_PER_COUNTED_BYTE: usize = 8;
/// After so many bytes of changes to images, only the newest change of each image is kept until the
/// window has handled those. The page doesn't wait.
const MOST_UNHANDLED_CHANGES: usize = 4 << 20;
/// How often to look whether the window has, if the process sends nothing.
const PAUSE: Duration = Duration::from_millis(5);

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
    /// Whether a page around this frame is from another site than the main page.
    is_apart: bool,
    /// The constellation doesn't know this page yet.
    is_early: bool,
    /// Whether it's the main page that its tab shows now.
    is_shown: bool,
    exited: PipelineExitSource,
    /// The canvases that the page waits for before it goes on, and the update that they need.
    waits_for: Option<(Epoch, Vec<ImageKey>)>,
    /// The update that it has told while it waited. Pictures of the page are taken once `Paint` knows
    /// of the right one.
    told: Option<Epoch>,
    /// Frames of this page that have closed.
    closed_frames: VecDeque<PipelineId>,
    shows: Shown,
}

/// What the last display list of a page shows.
#[derive(Default)]
struct Shown {
    frames: Vec<(PipelineId, Depth)>,
    fonts: HashSet<FontInstanceKey>,
    depth: Depth,
    /// What the browser keeps of the display list.
    bytes: u64,
    /// How many nodes its scroll tree has.
    nodes: usize,
    epoch: Epoch,
    moving: Moving,
}

impl Page {
    fn new(process: ScriptEventLoopId, tab: WebViewId, parent: Option<PipelineId>) -> Self {
        Self {
            process,
            tab,
            parent,
            top_site: None,
            is_apart: false,
            is_early: false,
            is_shown: false,
            exited: PipelineExitSource::empty(),
            waits_for: None,
            told: None,
            closed_frames: VecDeque::new(),
            shows: Shown::default(),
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
}

enum FontInstance {
    /// The key has been given out, but there's no font yet.
    Given,
    Web(FontKey),
    /// A font of the system.
    System,
}

/// What a system font looks like, apart from the font itself.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct SystemFontStyle {
    pub(crate) size: Au,
    pub(crate) flags: FontInstanceFlags,
    pub(crate) options: FontInstancePlatformOptions,
    pub(crate) variations: Vec<FontVariation>,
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
    /// Those that it has drawn with, in each tab.
    system_font_keys: HashMap<(PainterId, FontIdentifier), FontKey>,
    system_instances: HashMap<(FontKey, SystemFontStyle), FontInstanceKey>,
    bytes: u64,
    /// The largest display list that would have had room without the others.
    refused_list: u64,
}

impl Process {
    fn give_image_key(&mut self, key: ImageKey) {
        self.images.entry(key).or_insert(Image {
            exists: false,
            bytes: 0,
            animated: None,
            seen: None,
        });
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
        update: &mut ImageUpdate,
        most_bytes: u64,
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
                // shortcut: a still picture that is refused stays away until the page is loaded again,
                // ask the process for it once there's room when people with many tabs notice.
                let has_room = self.bytes + length as u64 <= most_bytes;
                ensure(has_room && has_few_tiles(descriptor), TOO_MANY)?;
                image.exists = true;
                image.animated = is_animated.then_some(length);
                length as u64
            }
            ImageUpdate::UpdateImage(_, descriptor, data, epoch) => {
                // The browser keeps all frames of these, whatever comes later.
                ensure(image.animated.is_none(), OTHER_IMAGE)?;
                // Also if it's refused, because a page may wait for it.
                image.seen = image.seen.max(*epoch);
                let length = check_image(descriptor, data)? as u64;
                // The limit can get lower, but what is there stays.
                let has_room = self.bytes - image.bytes + length <= most_bytes;
                if !has_few_tiles(descriptor) || !has_room && length > image.bytes {
                    ensure(image.exists, TOO_MANY)?;
                    // Nothing is better than something old, which could be wrong by now. An image
                    // that is removed and added again could still look like the old one, because
                    // WebRender counts its versions from the start then.
                    warn!("There's no room for an image of a page process");
                    *update = empty_image(key);
                    self.bytes -= image.bytes;
                    image.bytes = 0;
                    return Ok(());
                }
                if !image.exists {
                    // There was no room for it when it was new.
                    image.exists = true;
                    let whole = std::mem::replace(update, ImageUpdate::DeleteImage(key));
                    if let ImageUpdate::UpdateImage(_, descriptor, data, _) = whole {
                        *update = ImageUpdate::AddImage(key, descriptor, data, false);
                    }
                }
                length
            }
            ImageUpdate::UpdateImageForAnimation(_, descriptor) => {
                let length = image.animated.ok_or(OTHER_IMAGE)?;
                ensure(has_few_tiles(descriptor), TOO_MANY)?;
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

/// One pixel that nobody sees.
fn empty_image(key: ImageKey) -> ImageUpdate {
    let descriptor = ImageDescriptor::new(1, 1, ImageFormat::BGRA8, ImageDescriptorFlags::empty());
    let data = SerializableImageData::Raw(GenericSharedMemory::from_bytes(&[0; 4]));
    ImageUpdate::UpdateImage(key, descriptor, data, None)
}

fn length_of(data: &SerializableImageData) -> usize {
    match data {
        SerializableImageData::Raw(data) => data.len(),
        SerializableImageData::External(_) => 0,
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

/// See [`MOST_TILES`].
fn has_few_tiles(descriptor: &ImageDescriptor) -> bool {
    let tiles = |side: i32| (i64::from(side) + SIDE_OF_TILE - 1) / SIDE_OF_TILE;
    tiles(descriptor.size.width) * tiles(descriptor.size.height) <= MOST_TILES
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

fn size_of_map<K, V, S>(map: &HashMap<K, V, S>) -> usize {
    map.capacity() * size_of::<(K, V)>()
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
    /// How many keys pages have been given.
    keys: u64,
    /// Mixes the keys up, so that no page can tell from its own how many others were given.
    mixer: RandomState,
    /// See [`MOST_BYTES`].
    most_bytes: u64,
}

impl Rules {
    /// The pages that the tabs show, with their frames, and the part of each in one half of the
    /// bytes. It's divided between the tabs, so that no site can use up what those need. A page
    /// with frames has one half of its part for itself, and the frames share the rest.
    fn parts(&self) -> HashMap<PipelineId, u64> {
        let main_pages = self.pages.iter().filter(|(_, page)| page.is_shown);
        let most = self.most_bytes / 2 / main_pages.clone().count().max(1) as u64;
        let mut parts = HashMap::new();
        let mut pages: Vec<_> = main_pages.map(|(id, _)| (*id, most)).collect();
        while let Some((id, whole)) = pages.pop() {
            let Some(page) = self.pages.get(&id) else {
                continue;
            };
            let frames = &page.shows.frames;
            let own = if frames.is_empty() { whole } else { whole / 2 };
            parts.insert(id, own);
            let each = (whole - own) / frames.len().max(1) as u64;
            pages.extend(frames.iter().map(|(frame, _)| (*frame, each)));
        }
        parts
    }

    /// How many bytes of images and web fonts a process may have now. One half is for whoever
    /// comes first, and the other half is divided.
    fn most_bytes_of(&self, id: ScriptEventLoopId) -> u64 {
        let half = self.most_bytes / 2;
        let mut parts: HashMap<_, u64> = HashMap::new();
        for (page, part) in self.parts() {
            *parts.entry(self.pages[&page].process).or_default() += part;
        }
        let part = |id| parts.get(id).copied().unwrap_or_default();
        let others = || self.processes.iter().filter(|(other, _)| **other != id);
        let taken: u64 = others()
            .map(|(id, process)| process.bytes.saturating_sub(part(id)))
            .sum();
        // The parts get smaller with each tab, and pages in the history had one, so a page can get
        // less than its part.
        let left = 3 * half
            - others()
                .map(|(_, process)| process.bytes)
                .sum::<u64>()
                .min(3 * half);
        left.min(part(&id) + half.saturating_sub(taken))
    }

    /// How many bytes of display lists the browser may keep for a process.
    fn most_list_bytes(&self) -> u64 {
        self.most_bytes / 4
    }

    fn list_bytes_of(&self, id: ScriptEventLoopId) -> u64 {
        let pages = self.pages.values().filter(|page| page.process == id);
        pages.map(|page| page.shows.bytes).sum()
    }

    /// Whether pages that only the history of a tab still has should give back their bytes: if half
    /// of all is taken, and the processes of those pages have more than the part of this tab. Also
    /// if one of these processes has half of the display lists that it may have, or if there was no
    /// room for one.
    fn is_crowded(&self, tab: WebViewId) -> bool {
        let half = self.most_bytes / 2;
        let tabs = self.pages.values().filter(|page| page.is_shown).count() as u64;
        let shown = self.parts();
        let hidden = self
            .pages
            .iter()
            .filter(|(id, page)| page.tab == tab && !page.is_early && !shown.contains_key(id));
        let hidden: HashSet<_> = hidden.map(|(_, page)| page.process).collect();
        let bytes = |is_counted: &dyn Fn(&ScriptEventLoopId) -> bool| -> u64 {
            let counted = self.processes.iter().filter(|(id, _)| is_counted(id));
            counted.map(|(_, process)| process.bytes).sum()
        };
        let most_lists = self.most_list_bytes();
        let has_large_lists = |(id, process): (&_, &Process)| {
            let left = most_lists.saturating_sub(process.refused_list.max(most_lists / 2));
            hidden.contains(id) && self.list_bytes_of(*id) > left
        };
        bytes(&|_| true) > half && bytes(&|id| hidden.contains(id)) > half / tabs.max(1)
            || self.processes.iter().any(has_large_lists)
    }

    /// Makes a key that no process has.
    fn new_key<T>(&mut self, make: impl Fn(u32) -> T, has: impl Fn(&Process, &T) -> bool) -> T {
        loop {
            let key = make(self.mixer.hash_one(self.keys) as u32);
            self.keys += 1;
            if !self.processes.values().any(|process| has(process, &key)) {
                return key;
            }
        }
    }

    fn unused_font_key(&mut self, painter: PainterId) -> FontKey {
        self.new_key(
            |number| FontKey::new(painter.into(), number),
            |process, key| {
                process.fonts.contains_key(key)
                    || process.system_font_keys.values().any(|font| font == key)
            },
        )
    }

    fn unused_font_instance_key(&mut self, painter: PainterId) -> FontInstanceKey {
        self.new_key(
            |number| FontInstanceKey::new(painter.into(), number),
            |process, key| process.font_instances.contains_key(key),
        )
    }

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
        let is_own = self
            .pages
            .values()
            .any(|page| page.process == process && page.tab == tab && page.is_shown);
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
                self.show(page, Shown::default());
            },
            PaintMessage::UpdateEpoch {
                webview_id,
                pipeline_id,
                epoch,
            } => {
                self.own_page(process, webview_id, pipeline_id)?;
                let page = self.pages.get_mut(&pipeline_id);
                if let Some(page) = page.filter(|page| page.waits_for.is_some()) {
                    page.told = Some(epoch);
                    return Ok(Vec::new());
                }
            },
            PaintMessage::MoveBoxes(tab, page, ref boxes) => {
                self.own_page(process, tab, page)?;
                let shows = self.pages.get(&page).map(|page| &page.shows);
                // These are for a display list that was refused, or never came. shortcut: nobody
                // asks the page for a new one once there's room again.
                let Some(shows) = shows.filter(|shows| shows.epoch == boxes.epoch) else {
                    return Ok(Vec::new());
                };
                shows.moving.check(boxes)?;
            }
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
                // `end_canvas_waits` asks for this frame when the canvases are drawn.
                let pages = self.pages.values();
                let waiting: Vec<_> = pages
                    .filter(|page| page.process == process && page.waits_for.is_some())
                    .map(|page| PainterId::from(page.tab))
                    .collect();
                painters.retain(|painter| !waiting.contains(painter));
                if painters.is_empty() {
                    return Ok(Vec::new());
                }
                return Ok(vec![PaintMessage::GenerateFrame(painters)]);
            },
            PaintMessage::UpdateImages(painter, mut updates) => {
                let most_bytes = self.most_bytes_of(process);
                let owner = self.process(process)?;
                let mut result = Ok(());
                updates.retain(|update| {
                    let checked = owner.check_image_update(painter, update, most_bytes);
                    result = result.and(checked);
                    checked.is_ok()
                });
                let mut messages = Vec::new();
                if !updates.is_empty() {
                    messages.push(PaintMessage::UpdateImages(painter, updates));
                }
                messages.extend(self.end_canvas_waits(process));
                if messages.is_empty() {
                    result?;
                } else if let Err(reason) = result {
                    error!("Refused an image of a page process: {reason}");
                }
                return Ok(messages);
            },
            PaintMessage::DelayNewFrameForCanvas(tab, page, epoch, mut keys) => {
                // Only this process waits. `Paint` would hold back the whole window.
                self.own_page(process, tab, page)?;
                keys.truncate(MOST_WAITING_CANVASES);
                keys.shrink_to_fit();
                if let Some(page) = self.pages.get_mut(&page) {
                    page.waits_for = Some((epoch, keys));
                }
                return Ok(self.end_canvas_waits(process));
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
            | PaintMessage::GenerateImageKeysForPipeline(..)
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
        bytes: u64,
    ) -> Result<Around, Refused> {
        let page = page_id(info.pipeline_id).ok_or(OTHER_PAGE)?;
        self.own_page(process, tab, page)?;
        let old = self.pages.get(&page).map_or(0, |page| page.shows.bytes);
        let others = self.list_bytes_of(process) - old;
        let most_bytes = self.most_list_bytes();
        let own = self.process(process)?;
        // One that gets smaller always helps.
        if bytes > old && others + bytes > most_bytes {
            if bytes <= most_bytes {
                own.refused_list = own.refused_list.max(bytes);
            }
            return Err("the display lists of the process are too large");
        }
        ensure(
            drawing.images.iter().all(|key| own.has_or_had_image(key)),
            OTHER_IMAGE,
        )?;
        let mut fonts = HashSet::new();
        for key in &drawing.fonts {
            ensure(PainterId::from(*key) == PainterId::from(tab), OTHER_FONT)?;
            match own.font_instances.get(key) {
                Some(FontInstance::Web(_) | FontInstance::System) => {
                    fonts.insert(*key);
                }
                _ => return Err(OTHER_FONT),
            }
        }

        // The pages around this one, and how deep it is in them.
        let mut around = HashSet::new();
        let mut outside = Depth::default();
        let mut inner = page;
        while let Some(outer) = self.shown_in.get(&inner) {
            let frames = self
                .pages
                .get(outer)
                .map(|page| page.shows.frames.as_slice());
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
                self.show(*frame, Shown::default());
            }
        }
        let depth = drawing.depth;
        self.show(
            page,
            Shown {
                frames,
                fonts,
                depth,
                bytes,
                nodes: info.scroll_tree.nodes.len(),
                epoch: info.epoch,
                moving: drawing.moving,
            },
        );
        messages.after = self.remove_unused_fonts(process);
        Ok(messages)
    }

    /// How deep a page is, with the frames in it.
    fn depth_of(&self, page: PipelineId) -> Depth {
        let Some(page) = self.pages.get(&page) else {
            return Depth::default();
        };
        let shows = &page.shows;
        shows
            .frames
            .iter()
            .fold(shows.depth, |all, (frame, depth)| {
                all.max(depth.plus(self.depth_of(*frame)))
            })
    }

    /// Remembers what a page shows from now on.
    fn show(&mut self, id: PipelineId, shows: Shown) {
        let Some(page) = self.pages.get_mut(&id) else {
            return;
        };
        for (frame, _) in &page.shows.frames {
            self.shown_in.remove(frame);
        }
        for (frame, _) in &shows.frames {
            self.shown_in.insert(*frame, id);
        }
        page.shows = shows;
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
        for (frame, _) in &page.shows.frames {
            self.shown_in.remove(frame);
        }
        if let Some(outer) = page.parent.and_then(|parent| self.pages.get_mut(&parent)) {
            outer.closed_frames.push_back(id);
            if outer.closed_frames.len() > MOST_CLOSED_FRAMES {
                outer.closed_frames.pop_front();
            }
        }
        let mut messages = Vec::new();
        if !page.shows.fonts.is_empty() {
            // The browser keeps drawing a page that has gone until something else changes, so
            // its fonts couldn't be removed.
            messages.push(PaintMessage::SendInitialTransaction(page.tab, id.into()));
            messages.push(PaintMessage::PipelineExited(
                page.tab,
                id,
                PipelineExitSource::all(),
            ));
        }
        if page.waits_for.is_some() {
            // Other pages of the process may have asked for a frame in the meantime.
            messages.push(PaintMessage::GenerateFrame(vec![page.tab.into()]));
        }
        messages.extend(self.remove_unused_fonts(page.process));
        messages
    }

    /// Removes the fonts that a process doesn't need any more, once no page draws with them.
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
            for key in &page.shows.fonts {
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

    /// Tells the pages of a process to go on if all canvases that they wait for have been drawn.
    fn end_canvas_waits(&mut self, id: ScriptEventLoopId) -> Vec<PaintMessage> {
        let Some(process) = self.processes.get(&id) else {
            return Vec::new();
        };
        let mut messages = Vec::new();
        for (page_id, page) in &mut self.pages {
            if page.process != id {
                continue;
            }
            let Some((epoch, keys)) = &mut page.waits_for else {
                continue;
            };
            let is_missing = |image: &Image| image.seen < Some(*epoch);
            keys.retain(|key| process.images.get(key).is_some_and(is_missing));
            if keys.is_empty() {
                // This one goes to the page, see `Checkpoint::handle`.
                let (tab, epoch) = (page.tab, *epoch);
                if let Some(epoch) = page.told.take() {
                    messages.push(PaintMessage::UpdateEpoch {
                        webview_id: tab,
                        pipeline_id: *page_id,
                        epoch,
                    });
                }
                messages.push(PaintMessage::DelayNewFrameForCanvas(
                    tab,
                    *page_id,
                    epoch,
                    Vec::new(),
                ));
                messages.push(PaintMessage::GenerateFrame(vec![tab.into()]));
                page.waits_for = None;
            }
        }
        messages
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
                let fonts = process
                    .fonts
                    .keys()
                    .chain(process.system_font_keys.values());
                process.leaving_fonts.extend(fonts);
                process
                    .leaving_instances
                    .extend(process.font_instances.keys());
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
            rules: Arc::new(Mutex::new(Rules {
                most_bytes: MOST_BYTES.load(Ordering::Relaxed),
                ..Default::default()
            })),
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
        go_on: impl Fn(PipelineId) + Send + 'static,
    ) -> Result<CrossProcessPaintApi, SendError> {
        let (sender, receiver) = GenericCallback::new_blocking()?;
        let details = Process {
            site: site.data().cloned(),
            ..Default::default()
        };
        self.lock().processes.insert(process, details);
        let checkpoint = Checkpoint {
            process,
            go_on: Box::new(go_on),
            rules: self.clone(),
            unhandled_messages: 0,
            unhandled_bytes: 0,
            batches: VecDeque::new(),
            changed_bytes: 0,
            changes_handled: None,
            kept_changes: HashMap::new(),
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
        let (top_site, is_apart) = match parent {
            Some(parent) => rules.pages.get(&parent).map_or((None, true), |page| {
                let site = rules.processes.get(&page.process).map(|it| &it.site);
                let is_other = site != Some(&page.top_site);
                (page.top_site.clone(), page.is_apart || is_other)
            }),
            None => (details.site.clone(), false),
        };
        match rules.pages.get_mut(&id) {
            // The process has drawn it already.
            Some(page) if page.process == process && page.tab == tab => {
                page.parent = parent;
                page.top_site = top_site;
                page.is_apart = is_apart;
                page.is_early = false;
            }
            known => {
                if let Some(page) = known {
                    // Another process drew it, and what it shows goes with it.
                    let clear = PaintMessage::SendInitialTransaction(page.tab, id.into());
                    rules.show(id, Shown::default());
                    self.send_all(&rules, vec![clear]);
                }
                let mut page = Page::new(process, tab, parent);
                page.top_site = top_site;
                page.is_apart = is_apart;
                rules.pages.insert(id, page);
            }
        }
    }

    pub(crate) fn main_page_shown(&self, tab: WebViewId, id: PipelineId) {
        let mut rules = self.lock();
        for (other, page) in &mut rules.pages {
            if page.tab == tab {
                page.is_shown = *other == id;
            }
        }
    }

    /// See [`Rules::is_crowded`].
    pub(crate) fn is_crowded(&self, tab: WebViewId) -> bool {
        self.lock().is_crowded(tab)
    }

    /// Has to be called after the browser has told `Paint`.
    pub(crate) fn page_closed(&self, id: PipelineId, source: PipelineExitSource) {
        let mut rules = self.lock();
        let messages = rules.page_exited(id, source);
        self.send_all(&rules, messages);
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

    /// The site of the main page around `page`, and whether another site is in between. A page that
    /// isn't known yet, or that a request doesn't name, counts as one of the process's pages in `tab`
    /// if they all have the same. There's none for processes without a site of their own.
    pub(crate) fn top_site(
        &self,
        process: ScriptEventLoopId,
        page: Option<PipelineId>,
        tab: Option<WebViewId>,
    ) -> Option<(Host, bool)> {
        let rules = self.lock();
        rules.processes.get(&process)?.site.as_ref()?;
        let is_own = |page: &&Page| page.process == process && !page.is_early;
        if let Some(page) = page.and_then(|id| rules.pages.get(&id)).filter(is_own) {
            return Some((page.top_site.clone()?, page.is_apart));
        }
        let pages = || (rules.pages.values()).filter(|page| is_own(page) && Some(page.tab) == tab);
        let first = &pages().next()?.top_site;
        if pages().any(|page| page.top_site != *first) {
            return None;
        }
        Some((first.clone()?, pages().any(|page| page.is_apart)))
    }

    /// Whether the process's page with this name is the main page of its tab, or has only pages of
    /// its own site around it. Without a page like that, one of the others is enough.
    pub(crate) fn is_in_own_tab(&self, process: ScriptEventLoopId, name: Option<&str>) -> bool {
        let rules = self.lock();
        let own_site = rules
            .processes
            .get(&process)
            .and_then(|it| it.site.as_ref());
        let Some(own_site) = own_site else {
            return false;
        };
        let is_in_own = |page: &Page| !page.is_apart && page.top_site.as_ref() == Some(own_site);
        let is_known = |page: &Page| page.process == process && !page.is_early;
        let mut pages = rules.pages.iter().filter(|(_, page)| is_known(page));
        let named = name.and_then(|name| pages.clone().find(|(id, _)| id.to_string() == name));
        match named {
            Some((_, page)) => is_in_own(page),
            None => pages.any(|(_, page)| is_in_own(page)),
        }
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

    /// Returns the key of a system font in one size and style, and tells the window of it if it's new.
    /// Each process has keys of its own, so none learns what others draw with.
    pub(crate) fn system_font_instance(
        &self,
        process: ScriptEventLoopId,
        painter: PainterId,
        font: FontIdentifier,
        handle: impl FnOnce() -> NativeFontHandle,
        style: SystemFontStyle,
    ) -> Result<FontInstanceKey, Refused> {
        check_variations(&style.variations)?;
        ensure(style.size >= Au(0), "a font can't have this size")?;
        let mut rules = self.lock();
        let own = rules.process(process)?;
        ensure(own.system_fonts.contains(&font), OTHER_FONT)?;
        let name = (painter, font);
        let known = own.system_font_keys.get(&name).copied();
        if let Some(key) = known.and_then(|font| own.system_instances.get(&(font, style.clone()))) {
            return Ok(*key);
        }
        ensure(own.font_instances.len() < MOST_FONTS, TOO_MANY)?;

        let mut messages = Vec::new();
        let font = known.unwrap_or_else(|| {
            let key = rules.unused_font_key(painter);
            messages.push(PaintMessage::AddSystemFont(painter, key, handle()));
            key
        });
        let key = rules.unused_font_instance_key(painter);
        messages.push(PaintMessage::AddFontInstance(
            painter,
            key,
            font,
            style.size.to_f32_px(),
            style.flags,
            style.options,
            style.variations.clone(),
        ));
        let own = rules.process(process)?;
        own.system_font_keys.insert(name, font);
        own.system_instances.insert((font, style), key);
        own.font_instances.insert(key, FontInstance::System);
        // The display lists take the same way, so none can come before its fonts.
        self.send_all(&rules, messages);
        Ok(key)
    }

    /// Keys for web fonts are made here, so that no page waits for the window. See
    /// [`MOST_UNHANDLED_BATCHES`].
    pub(crate) fn new_font_key(
        &self,
        process: ScriptEventLoopId,
        painter: PainterId,
    ) -> Result<FontKey, Refused> {
        let mut rules = self.lock();
        ensure(rules.process(process)?.fonts.len() < MOST_FONTS, TOO_MANY)?;
        let key = rules.unused_font_key(painter);
        rules.process(process)?.fonts.insert(key, None);
        Ok(key)
    }

    pub(crate) fn new_font_instance_key(
        &self,
        process: ScriptEventLoopId,
        painter: PainterId,
    ) -> Result<FontInstanceKey, Refused> {
        let mut rules = self.lock();
        let instances = &rules.process(process)?.font_instances;
        ensure(instances.len() < MOST_FONTS, TOO_MANY)?;
        let key = rules.unused_font_instance_key(painter);
        let instances = &mut rules.process(process)?.font_instances;
        instances.insert(key, FontInstance::Given);
        Ok(key)
    }
}

type FontKeys = (Vec<FontKey>, Vec<FontInstanceKey>);

/// Reads the messages of one process.
struct Checkpoint {
    process: ScriptEventLoopId,
    /// Tells one of its pages that the canvases that it waits for have been drawn.
    go_on: Box<dyn Fn(PipelineId) + Send>,
    rules: PaintRules,
    /// The messages and bytes since the last batch.
    unhandled_messages: usize,
    unhandled_bytes: usize,
    /// The batches that the window may not have handled yet. Each answers when it has.
    batches: VecDeque<(GenericReceiver<FontKeys>, usize)>,
    /// The bytes of changes to images since the last question about them.
    changed_bytes: usize,
    /// Answers when the window has handled the last changes to images.
    changes_handled: Option<GenericReceiver<FontKeys>>,
    /// The newest changes since then, for each image.
    kept_changes: HashMap<ImageKey, ImageUpdate>,
}

impl Checkpoint {
    fn run(mut self, messages: GenericReceiver<PaintMessage>) {
        loop {
            let message = if self.kept_changes.is_empty() {
                messages.recv().map_err(TryReceiveError::ReceiveError)
            } else {
                messages.try_recv_timeout(PAUSE)
            };
            self.pass_on_kept_changes();
            match message {
                Ok(message) => {
                    let name: &'static str = (&message).into();
                    if let Err(reason) = self.handle(message) {
                        error!("Refused {name} from a page process: {reason}");
                    }
                    self.wait_if_far_ahead();
                }
                Err(TryReceiveError::Empty) => {}
                Err(TryReceiveError::ReceiveError(ReceiveError::Disconnected)) => return,
                Err(TryReceiveError::ReceiveError(error)) => {
                    warn!("Bad message from a page process: {error}");
                }
            }
        }
    }

    fn pass_on_images(
        &mut self,
        rules: &MutexGuard<'_, Rules>,
        painter: PainterId,
        updates: impl IntoIterator<Item = ImageUpdate>,
    ) {
        let mut now = Vec::new();
        for update in updates {
            match &update {
                ImageUpdate::UpdateImage(key, ..) if self.changes_handled.is_some() => {
                    self.kept_changes.insert(*key, update);
                    continue;
                }
                ImageUpdate::UpdateImage(_, _, data, _) => self.changed_bytes += length_of(data),
                ImageUpdate::AddImage(_, _, data, _) => {
                    self.unhandled_bytes += length_of(data) / IMAGE_BYTES_PER_COUNTED_BYTE;
                }
                ImageUpdate::DeleteImage(key) => {
                    self.kept_changes.remove(key);
                }
                ImageUpdate::UpdateImageForAnimation(..) => {}
            }
            now.push(update);
        }
        if !now.is_empty() {
            let message = PaintMessage::UpdateImages(painter, now.into_iter().collect());
            self.rules.send_all(rules, vec![message]);
        }
        if self.changed_bytes >= MOST_UNHANDLED_CHANGES {
            self.changed_bytes = 0;
            self.changes_handled = self.ask_window();
        }
    }

    fn pass_on_kept_changes(&mut self) {
        let answer = self.changes_handled.as_ref();
        if answer.is_some_and(|answer| matches!(answer.try_recv(), Err(TryReceiveError::Empty))) {
            return;
        }
        self.changes_handled = None;
        if self.kept_changes.is_empty() {
            return;
        }
        let rules = self.rules.clone();
        let mut rules = rules.lock();
        let mut changes: HashMap<PainterId, Vec<ImageUpdate>> = HashMap::new();
        for (key, change) in self.kept_changes.drain() {
            // The process may have ended.
            let process = rules.processes.get(&self.process);
            if process.is_some_and(|process| process.images.contains_key(&key)) {
                changes.entry(key.into()).or_default().push(change);
            }
        }
        for (painter, changes) in changes {
            self.pass_on_images(&rules, painter, changes);
            let frame = PaintMessage::GenerateFrame(vec![painter]);
            if let Ok(messages) = rules.check(self.process, frame) {
                self.rules.send_all(&rules, messages);
            }
        }
    }

    /// Asks for no fonts at all, just to get an answer when the window has handled what came before.
    fn ask_window(&self) -> Option<GenericReceiver<FontKeys>> {
        let (sender, receiver) = generic_channel::channel()?;
        let painter = PainterId::from(IdNamespace(u32::MAX));
        self.rules
            .paint
            .send(PaintMessage::GenerateFontKeys(0, 0, sender, painter));
        Some(receiver)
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
                let mut rules = self.rules.lock();
                ensure(rules.has_page_in(self.process, tab), OTHER_TAB)?;
                let images = &rules.process(self.process)?.images;
                ensure(images.len() < MOST_IMAGES, TOO_MANY)?;
                let namespace = PainterId::from(tab).into();
                let key = rules.new_key(
                    |number| ImageKey::new(namespace, number),
                    |process, key| process.has_or_had_image(key),
                );
                rules.process(self.process)?.give_image_key(key);
                drop(rules);
                let _ = answer.send(key);
                Ok(())
            }
            PaintMessage::AddFont(painter, key, data, index) => {
                self.add_font(painter, key, &data, index)
            }
            message => {
                let rules = self.rules.clone();
                let mut rules = rules.lock();
                // The window goes through the whole scroll tree for these.
                let page = match &message {
                    PaintMessage::MoveBoxes(_, page, _) => Some(*page),
                    PaintMessage::ScrollNodeByDelta(_, page, ..) => page_id(*page),
                    _ => None,
                };
                if let Some(page) = page.and_then(|page| rules.pages.get(&page)) {
                    self.unhandled_bytes += page.shows.nodes * BYTES_FOR_EACH_NODE;
                }
                for message in rules.check(self.process, message)? {
                    match message {
                        // The window would tell the page later while it's busy with other sites.
                        PaintMessage::DelayNewFrameForCanvas(_, page, ..) => (self.go_on)(page),
                        PaintMessage::UpdateImages(painter, updates) => {
                            self.pass_on_images(&rules, painter, updates);
                        }
                        message => self.rules.send_all(&rules, vec![message]),
                    }
                }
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
        }
        let font = font_messages::clean_web_font(data)?;

        let mut rules = self.rules.lock();
        let most_bytes = rules.most_bytes_of(self.process);
        let process = rules.process(self.process)?;
        // Many fonts are packed, so only this is their real size.
        let bytes = font.len() as u64;
        ensure(process.bytes + bytes <= most_bytes, TOO_MANY)?;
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
        self.unhandled_bytes += list.size_in_bytes();
        let kept = list.size_in_bytes()
            + size_of_val(info.scroll_tree.nodes.as_slice())
            + size_of_map(&info.iframes);

        // `Paint` waits for these as soon as it gets the message, so nothing here may depend on
        // the page any more.
        let (info_sender, display_list_info_receiver) =
            generic_channel::channel().ok_or(NO_CHANNEL)?;
        let (data_sender, display_list_data_receiver) =
            generic_channel::channel().ok_or(NO_CHANNEL)?;
        let (payload, display_list_descriptor) = list.into_data();
        {
            let mut rules = self.rules.lock();
            let around =
                rules.check_display_list(self.process, tab, &mut info, drawing, kept as u64)?;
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

    fn wait_if_far_ahead(&mut self) {
        self.unhandled_messages += 1;
        if self.unhandled_messages < MESSAGES_PER_BATCH
            && self.unhandled_bytes < MOST_UNHANDLED_BYTES / MOST_UNHANDLED_BATCHES
        {
            return;
        }
        self.unhandled_messages = 0;
        let bytes = std::mem::take(&mut self.unhandled_bytes);
        let Some(receiver) = self.ask_window() else {
            return;
        };
        self.batches.push_back((receiver, bytes));
        // Never for the last batch, which the window can't have handled yet.
        while self.batches.len() > MOST_UNHANDLED_BATCHES
            || self.batches.len() > 1
                && self.batches.iter().map(|batch| batch.1).sum::<usize>() >= MOST_UNHANDLED_BYTES
        {
            let Some((answer, _)) = self.batches.pop_front() else {
                return;
            };
            let _ = answer.recv();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use crossbeam_channel::{Receiver, unbounded};
    use embedder_traits::EventLoopWaker;
    use paint_api::display_list::MovedBoxes;
    use servo_base::generic_channel::SendError;
    use servo_base::id::{Index, PipelineNamespace, ScrollTreeNodeId};
    use servo_url::ServoUrl;
    use webrender_api::units::{DeviceIntSize, LayoutTransform, LayoutVector2D};
    use webrender_api::{
        AlphaType, ColorF, DisplayListBuilder, ExternalImageData, ExternalImageId,
        ExternalImageType, ExternalScrollId, GlyphInstance, ImageDescriptorFlags, ImageRendering,
        PipelineId as DrawnPageId,
    };

    use super::*;
    use crate::display_lists::tests::{build, common, info, plain, push_effect, rect, with_moving};

    pub(crate) struct NoWaker;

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
            go_on: Box::new(|_| ()),
            rules: rules.clone(),
            unhandled_messages: 0,
            unhandled_bytes: 0,
            batches: VecDeque::new(),
            changed_bytes: 0,
            changes_handled: None,
            kept_changes: HashMap::new(),
        }
    }

    /// The rules, and what they pass on.
    pub(crate) fn rules() -> (PaintRules, Receiver<Result<PaintMessage, SendError>>) {
        let (sender, paint) = unbounded();
        let rules = PaintRules::new(PaintProxy {
            sender,
            cross_process_paint_api: CrossProcessPaintApi::dummy(),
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
            rules.main_page_shown(tab, page_a);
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
            let mut rules = self.rules.lock();
            rules.process(process.process).unwrap().give_image_key(key);
            drop(rules);
            key
        }

        /// A web font of this process that is ready to be drawn with.
        fn web_font(&mut self, of_b: bool) -> (FontKey, FontInstanceKey) {
            let painter = self.painter();
            let checkpoint = if of_b { &mut self.b } else { &mut self.a };
            let process = checkpoint.process;
            let font = self.rules.new_font_key(process, painter).unwrap();
            let instance = self.rules.new_font_instance_key(process, painter).unwrap();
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

    #[test]
    fn a_page_only_moves_what_its_last_display_list_names() {
        let mut browser = Browser::new();
        let (tab, page) = (browser.tab, browser.page_a);
        let (info, list) = with_moving(page.into(), [2, 0]);
        assert_eq!(browser.a.display_list(tab, info, list), Ok(()));
        browser.sent();
        let still = LayoutTransform::identity();
        let node = |index| ScrollTreeNodeId { index };
        let boxes = |transforms: &[(ScrollTreeNodeId, LayoutTransform)], opacities: &[_]| {
            let (transforms, opacities) = (transforms.to_vec(), opacities.to_vec());
            let epoch = Epoch(1);
            MovedBoxes {
                epoch,
                transforms,
                opacities,
            }
        };
        let both = boxes(&[(node(2), still)], &[(0, 1.0)]);
        let message = PaintMessage::MoveBoxes(tab, page, both.clone());
        assert_eq!(browser.a.handle(message), Ok(()));
        assert_eq!(browser.sent(), ["MoveBoxes"]);
        assert!(browser.a.unhandled_bytes > 0);

        let broken = LayoutTransform::scale(f32::NAN, 1.0, 1.0);
        for wrong in [
            boxes(&[(node(1), still)], &[]),
            boxes(&[(node(2), still), (node(2), still)], &[]),
            boxes(&[(node(2), broken)], &[]),
            boxes(&[], &[(1, 0.5)]),
            boxes(&[], &[(0, 0.5), (0, 0.5)]),
            boxes(&[], &[(0, 1.5)]),
            boxes(&[], &[(0, f32::NAN)]),
        ] {
            let message = PaintMessage::MoveBoxes(tab, page, wrong);
            assert!(browser.a.handle(message).is_err());
        }
        // Another process, and another page of the same tab.
        let message = PaintMessage::MoveBoxes(tab, page, both.clone());
        assert_eq!(browser.b.handle(message), Err(OTHER_PAGE));

        // A new display list without anything that moves, and values for one that never came.
        assert_eq!(browser.draw(false, page, |_, _| {}), Ok(()));
        let message = PaintMessage::MoveBoxes(tab, page, both.clone());
        assert!(browser.a.handle(message).is_err());
        browser.sent();
        let epoch = Epoch(2);
        let message = PaintMessage::MoveBoxes(tab, page, MovedBoxes { epoch, ..both });
        assert_eq!(browser.a.handle(message), Ok(()));
        assert!(browser.sent().is_empty());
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
        let scroll_far = PaintMessage::ScrollViewportByDelta(tab, endless);
        assert_eq!(
            rules.check(browser.a.process, scroll_far).err(),
            Some(NOT_A_NUMBER)
        );
        // The next page is there, and this one is only in the history.
        drop(rules);
        browser.rules.main_page_shown(tab, page_b);
        let mut rules = browser.rules.lock();
        assert_eq!(
            rules.check(browser.a.process, scroll()).err(),
            Some(OTHER_TAB)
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
        browser.sent();
        browser.rules.page_opened(inner, b, tab, Some(outer));
        assert_eq!(browser.sent(), ["SendInitialTransaction"]);
        assert_eq!(browser.draw(false, inner, |_, _| {}), Err(OTHER_PAGE));
        assert_eq!(browser.draw(true, inner, |_, _| {}), Ok(()));
        browser.rules.page_opened(outer, a, tab, Some(page_a));
        assert_eq!(browser.draw(false, outer, |_, _| {}), Ok(()));

        // Not in a tab that the process has no page in.
        browser.tab = new_tab();
        assert_eq!(
            browser.draw(false, page(101, 3), |_, _| {}),
            Err(OTHER_PAGE)
        );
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

        // Its frames stay in the browser, so they still count.
        let (small, data) = pixels(1, 1, 4);
        let smaller = ImageUpdate::UpdateImage(key, small, copy(&data), None);
        let result = browser.a.handle(update(painter, smaller));
        assert_eq!(result, Err(OTHER_IMAGE));
        let rules = browser.rules.lock();
        assert_eq!(rules.processes[&browser.a.process].bytes, 64);
    }

    #[test]
    fn only_the_page_itself_waits_for_its_canvases() {
        let browser = Browser::new();
        let (tab, page) = (browser.tab, browser.page_a);
        let [first, second] = [1, 2].map(|key| browser.image_key(&browser.a, key));
        let other = browser.image_key(&browser.b, 3);
        let (descriptor, data) = pixels(2, 2, 16);
        let mut rules = browser.rules.lock();
        let mut names = |message| -> Vec<&'static str> {
            let messages = rules.check(browser.a.process, message).unwrap();
            for message in &messages {
                if let PaintMessage::DelayNewFrameForCanvas(.., keys) = message {
                    assert!(keys.is_empty());
                }
            }
            messages.iter().map(Into::into).collect()
        };
        let change = |change| update(browser.painter(), change);
        let drawn = |key, epoch| {
            change(ImageUpdate::UpdateImage(
                key,
                descriptor,
                copy(&data),
                Some(Epoch(epoch)),
            ))
        };
        let delay = |epoch, keys: &[ImageKey]| {
            PaintMessage::DelayNewFrameForCanvas(tab, page, Epoch(epoch), keys.to_vec())
        };
        let goes_on = ["DelayNewFrameForCanvas", "GenerateFrame"];
        let updated = [&["UpdateImages"], &goes_on[..]].concat();
        for key in [first, second] {
            names(change(ImageUpdate::AddImage(
                key,
                descriptor,
                copy(&data),
                false,
            )));
        }

        let told = || PaintMessage::UpdateEpoch {
            webview_id: tab,
            pipeline_id: page,
            epoch: Epoch(5),
        };
        assert_eq!(names(told()), ["UpdateEpoch"]);
        assert!(names(delay(5, &[first, second, other])).is_empty());
        assert!(names(told()).is_empty());
        let frame = || PaintMessage::GenerateFrame(vec![browser.painter()]);
        assert!(names(frame()).is_empty());
        assert_eq!(names(drawn(first, 5)), ["UpdateImages"]);
        assert_eq!(names(drawn(second, 4)), ["UpdateImages"]);
        let all_updated = ["UpdateImages", "UpdateEpoch", goes_on[0], goes_on[1]];
        assert_eq!(names(drawn(second, 5)), all_updated);
        assert_eq!(names(frame()), ["GenerateFrame"]);
        assert_eq!(names(drawn(second, 6)), ["UpdateImages"]);
        // This one was drawn first.
        assert_eq!(names(delay(6, &[second])), goes_on);
        // A picture that is refused doesn't come again.
        assert!(names(delay(7, &[second])).is_empty());
        let refused = change(ImageUpdate::UpdateImage(
            second,
            descriptor,
            SerializableImageData::Raw(GenericSharedMemory::from_bytes(&[0])),
            Some(Epoch(7)),
        ));
        assert_eq!(names(refused), goes_on);
        assert!(names(delay(7, &[first])).is_empty());
        assert_eq!(names(change(ImageUpdate::DeleteImage(first))), updated);

        // Another page of the process may have asked for a frame while this one waited.
        assert!(names(delay(8, &[second])).is_empty());
        drop(rules);
        browser.rules.page_closed(page, PipelineExitSource::all());
        let is_frame = |message| matches!(message, Ok(Ok(PaintMessage::GenerateFrame(_))));
        assert!(browser.paint.try_iter().map(Ok::<_, ()>).any(is_frame));
    }

    #[test]
    fn images_have_a_limit_for_all_pages() {
        let browser = Browser::new();
        browser.rules.lock().most_bytes = 64;
        let (descriptor, data) = pixels(2, 2, 16);
        let add = |process: &Checkpoint, number| {
            let key = browser.image_key(process, number);
            let add = ImageUpdate::AddImage(key, descriptor, copy(&data), false);
            let mut rules = browser.rules.lock();
            rules.check(process.process, update(browser.painter(), add))
        };
        // A frame gets no more than one half.
        for (number, fits) in [(1, true), (2, true), (3, false)] {
            assert_eq!(add(&browser.b, number).is_ok(), fits);
        }
        // The page that the tab shows still has the other one.
        for (number, fits) in [(11, true), (12, true), (13, false)] {
            assert_eq!(add(&browser.a, number).is_ok(), fits);
        }

        // With another tab, its part is smaller, but its images stay as they are.
        let (other, other_tab) = (checkpoint(&browser.rules, 103), new_tab());
        let other_page = page(1, 3);
        browser
            .rules
            .page_opened(other_page, other.process, other_tab, None);
        browser.rules.main_page_shown(other_tab, other_page);
        let key = browser.image_key(&browser.a, 11);
        let again = ImageUpdate::UpdateImage(key, descriptor, copy(&data), None);
        let mut rules = browser.rules.lock();
        assert!(
            rules
                .check(browser.a.process, update(browser.painter(), again))
                .is_ok()
        );
        assert_eq!(rules.most_bytes_of(browser.a.process), 16);
        assert_eq!(rules.most_bytes_of(other.process), 16);
        // Only pages that nobody sees can give something back.
        let frames = vec![(browser.page_b, Depth::default())];
        let shows = Shown {
            frames,
            ..Default::default()
        };
        rules.show(browser.page_a, shows);
        assert!(!rules.is_crowded(browser.tab));
        let hidden = Page::new(browser.a.process, browser.tab, None);
        rules.pages.insert(page(1, 4), hidden);
        assert!(rules.is_crowded(browser.tab) && !rules.is_crowded(other_tab));
        // The limit for everything together.
        rules.process(browser.b.process).unwrap().bytes = 64;
        assert_eq!(rules.most_bytes_of(other.process), 0);
    }

    #[test]
    fn frames_have_a_part_for_their_images() {
        let mut browser = Browser::new();
        let (page_a, page_b, other_page) = (browser.page_a, browser.page_b, page(1, 3));
        let mut other = checkpoint(&browser.rules, 103);
        let (process, tab, painter) = (other.process, browser.tab, browser.painter());
        browser
            .rules
            .page_opened(other_page, process, tab, Some(page_a));
        let result = browser.draw(false, page_a, |builder, id| {
            show_frame(builder, id, page_b);
            show_frame(builder, id, other_page);
        });
        assert_eq!(result, Ok(()));
        browser.rules.lock().most_bytes = 256;

        let (small, data) = pixels(2, 2, 16);
        let key = browser.image_key(&browser.b, 1);
        let add = ImageUpdate::AddImage(key, small, copy(&data), false);
        assert_eq!(browser.b.handle(update(painter, add)), Ok(()));
        // The other frame takes all that it can get.
        let mut has_room = |number| {
            let key = browser.image_key(&other, number);
            let add = ImageUpdate::AddImage(key, small, copy(&data), false);
            other.handle(update(painter, add)).is_ok()
        };
        assert_eq!((11..).take_while(|number| has_room(*number)).count(), 10);
        browser.sent();

        let mut change = |side| {
            let (descriptor, data) = pixels(side, side, (side * side * 4) as usize);
            let change = ImageUpdate::UpdateImage(key, descriptor, copy(&data), None);
            assert_eq!(browser.b.handle(update(painter, change)), Ok(()));
            let Some(Ok(PaintMessage::UpdateImages(_, mut updates))) =
                browser.paint.try_iter().next()
            else {
                panic!("no update");
            };
            let Some(ImageUpdate::UpdateImage(_, descriptor, ..)) = updates.pop() else {
                panic!("not a change");
            };
            descriptor.size.width
        };
        // The canvas in this frame can still get larger, but not without end. Then nothing is left
        // of the old one.
        assert_eq!([1, 2, 9, 2].map(&mut change), [1, 2, 1, 2]);
    }

    #[test]
    fn display_lists_have_a_limit_for_each_process() {
        let mut browser = Browser::new();
        browser.rules.lock().most_bytes = 4 << 20;
        let large = |builder: &mut DisplayListBuilder, page| {
            for _ in 0..5_000 {
                builder.push_rect(&common(page), rect(), ColorF::WHITE);
            }
        };
        let pages = (1..=1_000).map(|number| page(101, number));
        let drawn = pages
            .take_while(|page| browser.draw(false, *page, large).is_ok())
            .count();
        assert!((2..100).contains(&drawn), "{drawn}");
        // The pages in the history have to go, and other processes have their own limit.
        let hidden = Page::new(browser.a.process, browser.tab, None);
        browser.rules.lock().pages.insert(page(1, 4), hidden);
        assert!(browser.rules.is_crowded(browser.tab));
        assert_eq!(browser.draw(true, browser.page_b, large), Ok(()));
        // The same page again needs no more, and one that has gone leaves its room.
        assert_eq!(browser.draw(false, page(101, 1), large), Ok(()));
        assert!(browser.draw(false, browser.page_a, large).is_err());
        browser.rules.lock().remove_page(page(101, 1));
        assert_eq!(browser.draw(false, browser.page_a, large), Ok(()));
    }

    #[test]
    fn the_history_makes_room_for_a_large_page() {
        let mut browser = Browser::new();
        let (tab, shown, process) = (browser.tab, browser.page_a, browser.a.process);
        let (hidden, rules) = (page(1, 4), browser.rules.clone());
        rules.page_opened(hidden, process, tab, None);
        let mut draw = |page, rects| {
            browser.draw(false, page, |builder, id| {
                for _ in 0..rects {
                    builder.push_rect(&common(id), rect(), ColorF::WHITE);
                }
            })
        };
        assert_eq!(draw(hidden, 4_000), Ok(()));
        let bytes = rules.lock().list_bytes_of(process);
        rules.lock().most_bytes = 10 * bytes;
        assert!(!rules.is_crowded(tab));
        // There's room for two and a half of the hidden page.
        assert!(draw(shown, 8_000).is_err());
        assert!(rules.is_crowded(tab));
        rules.lock().remove_page(hidden);
        assert_eq!(draw(shown, 8_000), Ok(()));
        assert!(!rules.is_crowded(tab));
    }

    #[test]
    fn an_image_without_room_comes_later() {
        let mut browser = Browser::new();
        browser.rules.lock().most_bytes = 0;
        let key = browser.image_key(&browser.a, 1);
        let (descriptor, data) = pixels(2, 2, 16);
        let painter = browser.painter();
        let add = ImageUpdate::AddImage(key, descriptor, copy(&data), false);
        assert_eq!(browser.a.handle(update(painter, add)), Err(TOO_MANY));
        browser.rules.lock().most_bytes = 64;
        let mut change = || {
            let change = ImageUpdate::UpdateImage(key, descriptor, copy(&data), None);
            assert_eq!(browser.a.handle(update(painter, change)), Ok(()));
            let Some(Ok(PaintMessage::UpdateImages(_, updates))) = browser.paint.try_iter().next()
            else {
                panic!("no update");
            };
            matches!(updates[..], [ImageUpdate::AddImage(..)])
        };
        assert!(change());
        assert!(!change());
    }

    #[test]
    fn only_the_newest_changes_wait_for_the_window() {
        let mut browser = Browser::new();
        let (small, large) = (pixels(2, 2, 16), pixels(1024, 1024, MOST_UNHANDLED_CHANGES));
        let [first, second] = [1, 2].map(|key| browser.image_key(&browser.a, key));
        let painter = browser.painter();
        let mut send = |change| browser.a.handle(update(painter, change)).unwrap();
        for key in [first, second] {
            send(ImageUpdate::AddImage(key, small.0, copy(&small.1), false));
        }
        let change = |key, (descriptor, data): &(_, _)| {
            ImageUpdate::UpdateImage(key, *descriptor, copy(data), None)
        };
        send(change(first, &large));
        for _ in 0..3 {
            send(change(first, &small));
            send(change(second, &small));
        }
        send(ImageUpdate::DeleteImage(second));
        browser.a.pass_on_kept_changes();
        let sent: Vec<_> = browser.paint.try_iter().flatten().collect();
        // Two new images, the large change, the question and the end of an image.
        assert_eq!(sent.len(), 5);
        for message in sent {
            if let PaintMessage::GenerateFontKeys(_, _, answer, _) = message {
                answer.send((vec![], vec![])).unwrap();
            }
        }
        browser.a.pass_on_kept_changes();
        let sent: Vec<_> = browser.paint.try_iter().flatten().collect();
        let [
            PaintMessage::UpdateImages(_, changes),
            PaintMessage::GenerateFrame(_),
        ] = &sent[..]
        else {
            panic!("not passed on");
        };
        assert!(matches!(changes[..], [ImageUpdate::UpdateImage(key, ..)] if key == first));
    }

    #[test]
    fn fonts_belong_to_a_process() {
        let mut browser = Browser::new();
        let painter = browser.painter();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        let (font, instance) = browser.web_font(false);
        let shows = |key| move |builder: &mut DisplayListBuilder, id| show_text(builder, id, key);
        assert_eq!(browser.draw(false, page_a, shows(instance)), Ok(()));
        assert_eq!(browser.draw(true, page_b, shows(instance)), Err(OTHER_FONT));

        let process = browser.b.process;
        let own = browser.rules.new_font_instance_key(process, painter);
        let own = own.unwrap();
        // Not added yet.
        assert_eq!(browser.draw(true, page_b, shows(own)), Err(OTHER_FONT));
        let result = browser.b.handle(add_instance(painter, own, font));
        assert_eq!(result, Err(OTHER_FONT));
        let own_font = browser.rules.new_font_key(process, painter).unwrap();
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
        let (font, instance) = browser.web_font(true);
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
        let (font, instance) = browser.web_font(true);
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
        let (_, instance) = browser.web_font(true);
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

    fn native_font() -> NativeFontHandle {
        NativeFontHandle {
            path: "font".into(),
            #[cfg(target_os = "macos")]
            name: "font".into(),
            #[cfg(not(target_os = "macos"))]
            index: 0,
        }
    }

    #[test]
    fn system_fonts_are_for_who_asked() {
        let mut browser = Browser::new();
        let (page_a, page_b) = (browser.page_a, browser.page_b);
        let (painter, process) = (browser.painter(), browser.a.process);
        let shows = |key| move |builder: &mut DisplayListBuilder, id| show_text(builder, id, key);
        let made_up = FontInstanceKey::new(painter.into(), 7);
        assert_eq!(browser.draw(false, page_a, shows(made_up)), Err(OTHER_FONT));
        browser.sent();

        let rules = browser.rules.clone();
        let font = FontIdentifier::Web(ServoUrl::parse("https://fonts.example/a").unwrap());
        let ask_for = |process, size, variations| {
            let style = SystemFontStyle {
                size: Au(size),
                flags: FontInstanceFlags::empty(),
                options: FontInstancePlatformOptions::default(),
                variations,
            };
            rules.system_font_instance(process, painter, font.clone(), native_font, style)
        };
        let ask = |process, size| ask_for(process, size, vec![]);
        assert_eq!(ask(process, 960), Err(OTHER_FONT));
        rules.give_system_fonts(process, std::iter::once(font.clone()));
        let key = ask(process, 960).unwrap();
        // The window hears of each only once, and before any page draws with it.
        assert_eq!(browser.sent(), ["AddSystemFont", "AddFontInstance"]);
        assert_eq!(ask(process, 960), Ok(key));
        assert!(browser.sent().is_empty());
        assert_ne!(ask(process, 1200), Ok(key));
        assert_eq!(browser.sent(), ["AddFontInstance"]);
        assert_eq!(browser.draw(false, page_a, shows(key)), Ok(()));
        assert_eq!(browser.draw(true, page_b, shows(key)), Err(OTHER_FONT));

        assert!(ask(process, -1).is_err());
        let variation = |value| FontVariation { tag: 1, value };
        assert!(ask_for(process, 960, vec![variation(f32::NAN)]).is_err());
        assert!(ask_for(process, 960, vec![variation(1.0); 101]).is_err());

        // They stay until the process ends.
        browser.sent();
        let remove = PaintMessage::RemoveFonts(painter, vec![], vec![key]);
        assert_eq!(browser.a.handle(remove), Ok(()));
        assert!(browser.sent().is_empty());
        let messages = browser.rules.lock().keep_only(&HashSet::new());
        // The page still drawn with them is emptied first.
        let emptied = messages.iter().position(|message| {
            matches!(message, PaintMessage::SendInitialTransaction(_, page) if *page == page_a.into())
        });
        let first = messages
            .iter()
            .position(|message| matches!(message, PaintMessage::RemoveFonts(..)));
        assert!(emptied.is_some() && emptied < first, "{messages:?}");
        let removed: Vec<_> = messages
            .iter()
            .filter_map(|message| match message {
                PaintMessage::RemoveFonts(_, fonts, instances) => {
                    Some((fonts.len(), instances.len()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(removed, [(1, 2)]);
    }

    #[test]
    fn keys_come_from_the_browser() {
        // Nobody answers for the window here, so this also shows that no page waits for it.
        let mut browser = Browser::new();
        let tab = browser.tab;
        let mut ask = |of_b: bool, tab| {
            let (sender, receiver) = generic_channel::channel().unwrap();
            let process = if of_b { &mut browser.b } else { &mut browser.a };
            process.handle(PaintMessage::GenerateImageKey(tab, sender))?;
            Ok(receiver.recv().unwrap())
        };
        let key = ask(false, tab).unwrap();
        assert_ne!(ask(true, tab).unwrap(), key);
        assert_eq!(ask(false, new_tab()), Err(OTHER_TAB));

        // Keys that are in use are left out.
        browser.rules.lock().keys = 0;
        let (sender, receiver) = generic_channel::channel().unwrap();
        let ask = PaintMessage::GenerateImageKey(tab, sender);
        assert_eq!(browser.b.handle(ask), Ok(()));
        assert_ne!(receiver.recv().unwrap(), key);
        let rules = browser.rules.lock();
        assert_eq!(rules.keys, 3);
        assert!(rules.processes[&browser.a.process].has_or_had_image(&key));
        assert!(!rules.processes[&browser.b.process].has_or_had_image(&key));
    }

    #[test]
    fn a_process_waits_only_when_it_is_far_ahead() {
        let mut browser = Browser::new();
        let limit = MESSAGES_PER_BATCH * MOST_UNHANDLED_BATCHES;
        for _ in 0..limit {
            browser.a.wait_if_far_ahead();
        }
        let paint = browser.paint.clone();
        let window = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            let mut answers = 0;
            while let Ok(Ok(message)) = paint.recv_timeout(Duration::from_secs(1)) {
                if let PaintMessage::GenerateFontKeys(_, _, answer, _) = message {
                    answers += usize::from(answer.send((vec![], vec![])).is_ok());
                }
            }
            answers
        });
        let start = std::time::Instant::now();
        for _ in 0..MESSAGES_PER_BATCH {
            browser.a.wait_if_far_ahead();
        }
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(window.join().unwrap(), MOST_UNHANDLED_BATCHES + 1);
    }

    #[test]
    fn a_process_waits_only_for_what_it_sent_long_ago() {
        let mut browser = Browser::new();
        // Nobody answers this, but it's the newest.
        browser.b.unhandled_bytes = MOST_UNHANDLED_BYTES;
        browser.b.wait_if_far_ahead();
        browser.sent();
        let part = MOST_UNHANDLED_BYTES / MOST_UNHANDLED_BATCHES;
        for _ in 1..MOST_UNHANDLED_BATCHES {
            browser.a.unhandled_bytes = part;
            browser.a.wait_if_far_ahead();
        }
        let answer = || {
            let mut messages = browser.paint.try_iter().flatten();
            let Some(PaintMessage::GenerateFontKeys(_, _, answer, _)) = messages.next() else {
                panic!("not asked");
            };
            answer.send((vec![], vec![])).unwrap();
        };
        // The window is only one step behind each time.
        for _ in 0..3 {
            answer();
            browser.a.unhandled_bytes = part;
            browser.a.wait_if_far_ahead();
        }
    }

    #[test]
    fn a_page_goes_on_without_the_window() {
        // Nobody handles the messages for the window here.
        let mut browser = Browser::new();
        let (sender, told) = unbounded();
        browser.a.go_on = Box::new(move |page| sender.send(page).unwrap());
        let key = browser.image_key(&browser.a, 1);
        let (tab, page) = (browser.tab, browser.page_a);
        let (descriptor, data) = pixels(2, 2, 16);
        let add = ImageUpdate::AddImage(key, descriptor, copy(&data), false);
        let mut handle = |message| browser.a.handle(message).unwrap();
        handle(update(tab.into(), add));
        let wait = PaintMessage::DelayNewFrameForCanvas(tab, page, Epoch(1), vec![key]);
        handle(wait);
        assert!(told.try_recv().is_err());
        let drawn = ImageUpdate::UpdateImage(key, descriptor, copy(&data), Some(Epoch(1)));
        handle(update(tab.into(), drawn));
        assert_eq!(told.try_iter().collect::<Vec<_>>(), [page]);
        let names = ["UpdateImages", "UpdateImages", "GenerateFrame"];
        assert_eq!(browser.sent(), names);
    }

    #[test]
    fn the_channels_work() {
        let browser = Browser::new();
        let process = browser.a.process;
        let api = browser
            .rules
            .start(process, &Site::default(), |_| ())
            .unwrap();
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
