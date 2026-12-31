/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Checks what page processes ask the thread that knows the fonts of the system, and the web
//! fonts that they bring. [`crate::paint_messages`] remembers the keys that they get here.

use std::io::ErrorKind;
use std::thread;

use fonts::{FontIdentifier, SystemFontServiceMessage, SystemFontServiceProxySender};
use log::error;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{
    self, GenericReceiver, GenericSender, GenericSharedMemory, ReceiveError, SendError,
};
use servo_base::id::ScriptEventLoopId;

use crate::paint_messages::{PaintRules, Refused, SystemFontStyle};

const NO_ANSWER: Refused = "the thread for fonts gave no answer";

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
                        // Pages have to end without the thread, and notice it by this end.
                        if reason == NO_ANSWER
                            && self.fonts.send(SystemFontServiceMessage::Ping).is_err()
                        {
                            return;
                        }
                    }
                }
                Err(ReceiveError::Disconnected) => return,
                // Unlike a message that can't be read, other errors would come again and again.
                Err(ReceiveError::Io(error)) if error.kind() != ErrorKind::InvalidData => {
                    error!("The channel for fonts of a page process is broken: {error}");
                    return;
                }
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
                // The thread for fonts would wait for the window here.
                let FontIdentifier::Local(local) = &font else {
                    return Err("it isn't a font of the system");
                };
                let local = local.clone();
                let handle = || local.native_font_handle();
                let style = SystemFontStyle {
                    size,
                    flags,
                    options,
                    variations,
                };
                let _ =
                    answer.send(rules.system_font_instance(process, painter, font, handle, style)?);
            }
            SystemFontServiceMessage::GetFontKey(painter, answer) => {
                rules.check_painter(process, painter)?;
                let _ = answer.send(rules.new_font_key(process, painter)?);
            }
            SystemFontServiceMessage::GetFontInstanceKey(painter, answer) => {
                rules.check_painter(process, painter)?;
                let _ = answer.send(rules.new_font_instance_key(process, painter)?);
            }
            SystemFontServiceMessage::PrefetchFontKeys(_) | SystemFontServiceMessage::Ping => {}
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
        let (sender, receiver) = generic_channel::channel().ok_or(NO_ANSWER)?;
        self.fonts.send(message(sender)).map_err(|error| {
            error!("Couldn't ask the thread for fonts: {error}");
            NO_ANSWER
        })?;
        // Whether the channel was closed, or the answer couldn't be read.
        receiver.recv().map_err(|error| {
            error!("No answer from the thread for fonts: {error}");
            NO_ANSWER
        })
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
    use style::values::computed::font::{GenericFontFamily, SingleFontFamily};
    use webrender_api::units::Au;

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

    fn font_service() -> SystemFontServiceProxySender {
        let (sender, receiver) = generic_channel::channel().unwrap();
        thread::spawn(move || {
            while let Ok(message) = receiver.recv() {
                match message {
                    SystemFontServiceMessage::GetFontTemplates(.., answer) => {
                        let _ = answer.send(Vec::<FontTemplate>::new());
                    }
                    _ => panic!("this may not come here"),
                }
            }
        });
        SystemFontServiceProxySender(sender)
    }

    fn rules() -> PaintRules {
        let (sender, _paint) = crossbeam_channel::unbounded();
        PaintRules::new(PaintProxy {
            sender,
            cross_process_paint_api: CrossProcessPaintApi::dummy(),
            event_loop_waker: Box::new(NoWaker),
        })
    }

    #[test]
    fn pages_notice_that_the_thread_for_fonts_is_gone() {
        let (fonts, thread) = generic_channel::channel().unwrap();
        let checkpoint = FontCheckpoint {
            process: ScriptEventLoopId::new(),
            rules: rules(),
            fonts,
        };
        let (page, messages) = generic_channel::channel().unwrap();
        let checkpoint = thread::spawn(move || checkpoint.run(&messages));
        // The thread serves all pages, so one can't keep it busy with these.
        page.send(SystemFontServiceMessage::Ping).unwrap();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        let family = SingleFontFamily::Generic(GenericFontFamily::SansSerif);
        page.send(SystemFontServiceMessage::GetFontTemplates(
            None, family, sender,
        ))
        .unwrap();
        assert!(matches!(
            thread.recv(),
            Ok(SystemFontServiceMessage::GetFontTemplates(..))
        ));
        drop(thread);
        checkpoint.join().unwrap();
    }

    #[test]
    fn fonts_are_only_for_own_tabs() {
        let rules = rules();
        let process = ScriptEventLoopId::new();
        let _paint_api = rules.start(process, &Site::default(), |_| ()).unwrap();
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

        // Web fonts don't come from here, whatever the page says.
        let url = ServoUrl::parse("https://fonts.example/a").unwrap();
        let (sender, receiver) = generic_channel::channel().unwrap();
        let ask = SystemFontServiceMessage::GetFontInstance(
            own,
            FontIdentifier::Web(url),
            Au(960),
            Default::default(),
            Default::default(),
            vec![],
            sender,
        );
        assert!(checkpoint.handle(ask).is_err());
        assert!(receiver.recv().is_err());

        let (sender, _receiver) = generic_channel::channel().unwrap();
        let exit = SystemFontServiceMessage::Exit(sender);
        assert!(checkpoint.handle(exit).is_err());
    }
}
