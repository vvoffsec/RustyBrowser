/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Checks what page processes ask the thread that knows the fonts of the system, and the web
//! fonts that they bring. [`crate::paint_messages`] remembers the keys that they get here.

use std::thread;

use fonts::{SystemFontServiceMessage, SystemFontServiceProxySender};
use log::error;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{
    self, GenericReceiver, GenericSender, GenericSharedMemory, ReceiveError, SendError,
};
use servo_base::id::ScriptEventLoopId;
use webrender_api::units::Au;

use crate::paint_messages::{PaintRules, Refused, check_variations};

/// Starts the checkpoint for a new process, and returns the channel for the process.
pub(crate) fn start(
    process: ScriptEventLoopId,
    rules: PaintRules,
    fonts: SystemFontServiceProxySender,
) -> Result<SystemFontServiceProxySender, SendError> {
    let (sender, receiver) = generic_channel::channel().ok_or(SendError::Disconnected)?;
    let checkpoint = FontCheckpoint {
        process,
        rules,
        fonts: fonts.0,
    };
    thread::Builder::new()
        .name("PageFonts".to_owned())
        .spawn(move || checkpoint.run(&receiver))?;
    Ok(SystemFontServiceProxySender(sender))
}

struct FontCheckpoint {
    process: ScriptEventLoopId,
    rules: PaintRules,
    fonts: GenericSender<SystemFontServiceMessage>,
}

impl FontCheckpoint {
    fn run(self, messages: &GenericReceiver<SystemFontServiceMessage>) {
        loop {
            match messages.recv() {
                Ok(message) => {
                    if let Err(reason) = self.handle(message) {
                        error!("Refused a message about fonts from a page process: {reason}");
                    }
                }
                Err(ReceiveError::Disconnected) => return,
                Err(error) => error!("Bad message about fonts from a page process: {error}"),
            }
        }
    }

    /// The thread for fonts serves all processes, so it never gets a channel of a page.
    fn handle(&self, message: SystemFontServiceMessage) -> Result<(), Refused> {
        let Self { process, rules, .. } = self;
        let process = *process;
        match message {
            SystemFontServiceMessage::GetFontTemplates(descriptor, family, answer) => {
                let templates = self.ask(|sender| {
                    SystemFontServiceMessage::GetFontTemplates(descriptor, family, sender)
                })?;
                let identifiers = templates.iter().map(|font| font.identifier.clone());
                rules.give_system_fonts(process, identifiers);
                let _ = answer.send(templates);
            }
            SystemFontServiceMessage::GetFontInstance(
                painter,
                font,
                size,
                flags,
                options,
                variations,
                answer,
            ) => {
                rules.check_painter(process, painter)?;
                rules.check_system_font(process, &font)?;
                check_variations(&variations)?;
                if size < Au(0) {
                    return Err("a font can't have this size");
                }
                let key = self.ask(|sender| {
                    SystemFontServiceMessage::GetFontInstance(
                        painter, font, size, flags, options, variations, sender,
                    )
                })?;
                rules.give_system_font_instance(process, key)?;
                let _ = answer.send(key);
            }
            SystemFontServiceMessage::PrefetchFontKeys(painter) => {
                rules.check_painter(process, painter)?;
                let _ = self.fonts.send(message);
            }
            SystemFontServiceMessage::GetFontKey(painter, answer) => {
                rules.check_painter(process, painter)?;
                let key =
                    self.ask(|sender| SystemFontServiceMessage::GetFontKey(painter, sender))?;
                rules.give_font_key(process, key)?;
                let _ = answer.send(key);
            }
            SystemFontServiceMessage::GetFontInstanceKey(painter, answer) => {
                rules.check_painter(process, painter)?;
                let key = self
                    .ask(|sender| SystemFontServiceMessage::GetFontInstanceKey(painter, sender))?;
                rules.give_font_instance_key(process, key)?;
                let _ = answer.send(key);
            }
            SystemFontServiceMessage::Ping => {}
            SystemFontServiceMessage::CollectMemoryReport(_)
            | SystemFontServiceMessage::Exit(_) => {
                return Err("only the browser itself may send it");
            }
        }
        Ok(())
    }

    fn ask<T>(
        &self,
        message: impl FnOnce(GenericSender<T>) -> SystemFontServiceMessage,
    ) -> Result<T, Refused>
    where
        T: for<'de> Deserialize<'de> + Serialize,
    {
        const NO_ANSWER: Refused = "the thread for fonts has ended";
        let (sender, receiver) = generic_channel::channel().ok_or(NO_ANSWER)?;
        self.fonts.send(message(sender)).map_err(|_| NO_ANSWER)?;
        receiver.recv().map_err(|_| NO_ANSWER)
    }
}

/// Copies a web font, so that the page can't change it any more, and takes out what fonts don't
/// need. The page has done the same, but it can't be trusted to.
pub(crate) fn clean_web_font(data: &[u8]) -> Result<GenericSharedMemory, Refused> {
    let copy = data.to_vec();
    let font = fontsan::process(&copy).map_err(|_| "a web font is broken")?;
    drop(copy);
    check_that_it_opens(&font)?;
    Ok(GenericSharedMemory::from_vec(font))
}

/// WebRender relies on FreeType to open every font that it gets.
#[cfg(all(unix, not(target_os = "macos")))]
fn check_that_it_opens(font: &[u8]) -> Result<(), Refused> {
    use fonts::platform::font::PlatformFont;
    use fonts::{FontData, FontIdentifier, PlatformFontMethods};

    let identifier = FontIdentifier::ArrayBuffer(uuid::Uuid::nil());
    PlatformFont::new_from_data(identifier, &FontData::from_bytes(font), None)
        .map(|_| ())
        .map_err(|_| "a web font can't be opened")
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn check_that_it_opens(_font: &[u8]) -> Result<(), Refused> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use embedder_traits::EventLoopWaker;
    use fonts::{FontIdentifier, FontTemplate};
    use paint_api::{CrossProcessPaintApi, PaintProxy};
    use servo_base::id::{
        Index, PainterId, PipelineId, PipelineNamespaceId, TEST_BROWSING_CONTEXT_ID, WebViewId,
    };
    use servo_url::ServoUrl;
    use webrender_api::{FontInstanceKey, FontKey, FontVariation};

    use super::*;
    use crate::site::Site;

    /// A font with a single letter, made for these tests.
    pub(crate) const FONT: &[u8] = include_bytes!("../../tests/tiny.ttf");

    #[test]
    fn web_fonts_are_cleaned() {
        let font = clean_web_font(FONT).unwrap();
        // Pages send what they have cleaned themselves.
        assert!(clean_web_font(&font).is_ok());
        assert!(clean_web_font(b"").is_err());
        assert!(clean_web_font(&FONT[..FONT.len() / 2]).is_err());
        assert!(clean_web_font(&[0; 1000]).is_err());
    }

    struct NoWaker;

    impl EventLoopWaker for NoWaker {
        fn clone_box(&self) -> Box<dyn EventLoopWaker> {
            Box::new(NoWaker)
        }
        fn wake(&self) {}
    }

    /// Answers with the same keys each time.
    fn font_service() -> SystemFontServiceProxySender {
        let (sender, receiver) = generic_channel::channel().unwrap();
        thread::spawn(move || {
            while let Ok(message) = receiver.recv() {
                match message {
                    SystemFontServiceMessage::GetFontTemplates(.., answer) => {
                        let _ = answer.send(Vec::<FontTemplate>::new());
                    }
                    SystemFontServiceMessage::GetFontInstance(painter, .., answer) => {
                        let _ = answer.send(FontInstanceKey::new(painter.into(), 1));
                    }
                    SystemFontServiceMessage::GetFontKey(painter, answer) => {
                        let _ = answer.send(FontKey::new(painter.into(), 2));
                    }
                    SystemFontServiceMessage::GetFontInstanceKey(painter, answer) => {
                        let _ = answer.send(FontInstanceKey::new(painter.into(), 3));
                    }
                    _ => panic!("this may not come here"),
                }
            }
        });
        SystemFontServiceProxySender(sender)
    }

    #[test]
    fn fonts_are_only_for_own_tabs() {
        let (sender, _paint) = crossbeam_channel::unbounded();
        let rules = PaintRules::new(PaintProxy {
            sender,
            cross_process_paint_api: CrossProcessPaintApi::dummy(),
            event_loop_waker: Box::new(NoWaker),
        });
        let process = ScriptEventLoopId::new();
        let _paint_api = rules.start(process, &Site::default()).unwrap();
        let tab = WebViewId::mock_for_testing(TEST_BROWSING_CONTEXT_ID);
        let page = PipelineId {
            namespace_id: PipelineNamespaceId(1),
            index: Index::new(1).unwrap(),
        };
        rules.page_opened(page, process, tab, None);
        let checkpoint = FontCheckpoint {
            process,
            rules: rules.clone(),
            fonts: font_service().0,
        };

        let own = PainterId::from(tab);
        for (painter, is_allowed) in [(own, true), (PainterId::next(), false)] {
            let (sender, receiver) = generic_channel::channel().unwrap();
            let ask = SystemFontServiceMessage::GetFontKey(painter, sender);
            assert_eq!(checkpoint.handle(ask).is_ok(), is_allowed);
            assert_eq!(receiver.recv().is_ok(), is_allowed);
            let (sender, receiver) = generic_channel::channel().unwrap();
            let ask = SystemFontServiceMessage::GetFontInstanceKey(painter, sender);
            assert_eq!(checkpoint.handle(ask).is_ok(), is_allowed);
            assert_eq!(receiver.recv().is_ok(), is_allowed);
        }

        // Only a font that the font service has named can be opened.
        let url = ServoUrl::parse("https://fonts.example/a").unwrap();
        let font = FontIdentifier::Web(url);
        let open = |size, variations| {
            let (sender, receiver) = generic_channel::channel().unwrap();
            let (flags, options) = (Default::default(), Default::default());
            let ask = SystemFontServiceMessage::GetFontInstance(
                own,
                font.clone(),
                size,
                flags,
                options,
                variations,
                sender,
            );
            checkpoint.handle(ask).is_ok() && receiver.recv().is_ok()
        };
        assert!(!open(Au(960), vec![]));
        rules.give_system_fonts(process, std::iter::once(font.clone()));
        assert!(open(Au(960), vec![]));
        assert!(!open(Au(-1), vec![]));
        let variation = |value| FontVariation { tag: 1, value };
        assert!(!open(Au(960), vec![variation(f32::NAN)]));
        assert!(!open(Au(960), vec![variation(1.0); 101]));

        let (sender, _receiver) = generic_channel::channel().unwrap();
        let exit = SystemFontServiceMessage::Exit(sender);
        assert!(checkpoint.handle(exit).is_err());
    }
}
