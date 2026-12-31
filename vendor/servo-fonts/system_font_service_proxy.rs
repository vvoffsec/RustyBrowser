/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

use fonts_traits::{SystemFontServiceMessage, SystemFontServiceProxySender};
use hashlink::LruCache;
use log::{debug, error};
use malloc_size_of_derive::MallocSizeOf;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericSender};
use servo_base::id::PainterId;
use style::values::computed::font::SingleFontFamily;
use webrender_api::units::Au;
use webrender_api::{
    FontInstanceFlags, FontInstanceKey, FontInstancePlatformOptions, FontKey, FontVariation,
};

use crate::font_context::FontCacheKey;
use crate::{FontDescriptor, FontIdentifier, FontRef, FontTemplateRef, SkrifaFont};

const SYSTEM_FONT_CACHE_CAPACITY: usize = 256;

/// How long nobody asks again after a question had no answer twice.
pub(crate) const PAUSE_WITHOUT_ANSWER: Duration = Duration::from_secs(1);

#[derive(Debug, Eq, Hash, MallocSizeOf, PartialEq)]
struct FontTemplateCacheKey {
    font_descriptor: Option<FontDescriptor>,
    family_descriptor: SingleFontFamily,
}

#[derive(MallocSizeOf)]
enum SkrifaFontCacheEntry {
    /// A cache entry exists for a particular [`FontIdentifier`], but the `skrifa::Font`
    /// for it could not be created. This typically means the font data is corrupted.
    CouldNotCreate,
    /// A cache entry exists for a [`SkrifaFont`], which may or may not be upgradeable
    /// if there are any surviving references to it elsewhere in Servo.
    Font(Weak<SkrifaFont>),
}

impl SkrifaFontCacheEntry {
    /// Returns `Some(Some(...))` when this entry can be converted into a non-weak [`SkrifaFont`]
    /// reference, `Some(None)` when the font entry represents a font that could not be created
    /// properly, and `None` when the entry is for a dropped [`SkrifaFont`].
    fn get(&self) -> Option<Option<Arc<SkrifaFont>>> {
        match self {
            Self::CouldNotCreate => Some(None),
            Self::Font(weak) => weak.upgrade().map(Some),
        }
    }

    fn is_stale(&self) -> bool {
        matches!(self, Self::Font(weak_font) if weak_font.strong_count() == 0)
    }
}

impl From<Option<&Arc<SkrifaFont>>> for SkrifaFontCacheEntry {
    fn from(maybe_font: Option<&Arc<SkrifaFont>>) -> Self {
        match maybe_font {
            Some(font) => Self::Font(Arc::downgrade(font)),
            None => Self::CouldNotCreate,
        }
    }
}

/// The public interface to the [`SystemFontService`], used by per-Document
/// `FontContext` instances.
#[derive(MallocSizeOf)]
pub struct SystemFontServiceProxy {
    sender: GenericSender<SystemFontServiceMessage>,
    /// If there was no answer, the time when it was asked.
    templates: RwLock<HashMap<FontTemplateCacheKey, Result<Vec<FontTemplateRef>, Instant>>>,
    system_font_cache: Mutex<LruCache<FontCacheKey, Option<FontRef>>>,
    skrifa_fonts: RwLock<HashMap<FontIdentifier, SkrifaFontCacheEntry>>,
}

impl SystemFontServiceProxy {
    pub fn new(sender: &SystemFontServiceProxySender) -> Arc<Self> {
        Self {
            sender: sender.0.clone(),
            templates: Default::default(),
            system_font_cache: Mutex::new(LruCache::new(SYSTEM_FONT_CACHE_CAPACITY)),
            skrifa_fonts: Default::default(),
        }
        .into()
    }

    pub fn exit(&self) {
        let (response_chan, response_port) = generic_channel::channel().unwrap();
        self.sender
            .send(SystemFontServiceMessage::Exit(response_chan))
            .expect("Couldn't send SystemFontService exit message");
        response_port
            .recv()
            .expect("Couldn't receive SystemFontService reply");
    }

    pub fn to_sender(&self) -> SystemFontServiceProxySender {
        SystemFontServiceProxySender(self.sender.clone())
    }

    /// Asks the thread for fonts, and once more if there's no answer. One that is lost must not end
    /// the page, which goes on without the font then.
    // shortcut: that text stays empty until the next layout, ask for one if answers get lost often
    fn ask<T: Serialize + for<'de> Deserialize<'de>>(
        &self,
        message: impl Fn(GenericSender<T>) -> SystemFontServiceMessage,
    ) -> Option<T> {
        for attempt in 0..2 {
            if attempt > 0 {
                // Files for a channel can be short for a moment.
                thread::sleep(Duration::from_millis(50));
            }
            let Some((sender, receiver)) = generic_channel::channel() else {
                error!("Couldn't create a channel for a question about fonts");
                continue;
            };
            if let Err(error) = self.sender.send(message(sender)) {
                error!("Couldn't send a question about fonts: {error}");
            } else {
                match receiver.recv() {
                    Ok(answer) => return Some(answer),
                    Err(error) => error!("No answer to a question about fonts: {error}"),
                }
            }
            self.sender
                .send(SystemFontServiceMessage::Ping)
                .expect("SystemFontService has already exited.");
        }
        None
    }

    pub fn get_system_font_instance(
        &self,
        identifier: FontIdentifier,
        size: Au,
        flags: FontInstanceFlags,
        options: FontInstancePlatformOptions,
        variations: Vec<FontVariation>,
        painter_id: PainterId,
    ) -> Option<FontInstanceKey> {
        self.ask(|answer| {
            SystemFontServiceMessage::GetFontInstance(
                painter_id,
                identifier.clone(),
                size,
                flags,
                options,
                variations.clone(),
                answer,
            )
        })
    }

    /// `None` if there was no answer.
    pub fn find_matching_font_templates(
        &self,
        descriptor_to_match: Option<&FontDescriptor>,
        family_descriptor: &SingleFontFamily,
    ) -> Option<Vec<FontTemplateRef>> {
        let cache_key = FontTemplateCacheKey {
            font_descriptor: descriptor_to_match.cloned(),
            family_descriptor: family_descriptor.clone(),
        };
        match self.templates.read().get(&cache_key) {
            Some(Ok(templates)) => return Some(templates.clone()),
            Some(Err(asked)) if asked.elapsed() < PAUSE_WITHOUT_ANSWER => return None,
            _ => {},
        }

        debug!(
            "SystemFontServiceProxy: cache miss for template_descriptor={:?} family_descriptor={:?}",
            descriptor_to_match, family_descriptor
        );

        let templates = self.ask(|answer| {
            SystemFontServiceMessage::GetFontTemplates(
                descriptor_to_match.cloned(),
                family_descriptor.clone(),
                answer,
            )
        });
        let templates = templates
            .map(|templates| templates.into_iter().map(FontTemplateRef::new).collect())
            .ok_or_else(Instant::now);
        self.templates.write().insert(cache_key, templates.clone());

        templates.ok()
    }

    pub fn generate_font_key(&self, painter_id: PainterId) -> Option<FontKey> {
        self.ask(|answer| SystemFontServiceMessage::GetFontKey(painter_id, answer))
    }

    pub fn generate_font_instance_key(&self, painter_id: PainterId) -> Option<FontInstanceKey> {
        self.ask(|answer| SystemFontServiceMessage::GetFontInstanceKey(painter_id, answer))
    }

    pub fn prefetch_font_keys_for_painter(&self, painter_id: PainterId) {
        let _ = self
            .sender
            .send(SystemFontServiceMessage::PrefetchFontKeys(painter_id));
    }

    pub fn skrifa_font(
        &self,
        font_identifier: &FontIdentifier,
        create_function: impl FnOnce() -> Option<Arc<SkrifaFont>>,
    ) -> Option<Arc<SkrifaFont>> {
        if let Some(font) = self
            .skrifa_fonts
            .read()
            .get(font_identifier)
            .and_then(SkrifaFontCacheEntry::get)
        {
            return font;
        }

        let mut cache = self.skrifa_fonts.write();
        if let Some(font) = cache
            .get(font_identifier)
            .and_then(SkrifaFontCacheEntry::get)
        {
            return font;
        }

        let font = create_function();
        cache.retain(|_, entry| !entry.is_stale());
        cache.insert(font_identifier.clone(), font.as_ref().into());
        font
    }

    pub(crate) fn system_font_cache(&self) -> &Mutex<LruCache<FontCacheKey, Option<FontRef>>> {
        &self.system_font_cache
    }
}
