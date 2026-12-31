//! The thread for the fonts of the system, which all pages share. This test has its own program,
//! because the setting for real channels is for a whole program.

use std::sync::Once;
use std::thread;
use std::time::Duration;

use fonts::{
    SystemFontService, SystemFontServiceMessage, SystemFontServiceProxy,
    SystemFontServiceProxySender,
};
use ipc_channel::ipc;
use paint_api::CrossProcessPaintApi;
use profile_traits::mem::ProfilerChan;
use servo_base::generic_channel::{self, GenericSender};
use servo_base::id::TEST_PAINTER_ID;
use servo_config::opts::{Opts, initialize_options};
use style::values::computed::font::{GenericFontFamily, SingleFontFamily};
use webrender_api::{FontKey, IdNamespace};

/// The first channel sets the options for the whole program, whichever test opens it.
fn use_real_channels() {
    static OPTIONS: Once = Once::new();
    OPTIONS.call_once(|| {
        initialize_options(Opts {
            multiprocess: true,
            ..Default::default()
        });
    });
}

#[test]
fn fonts_still_work_after_a_message_that_cannot_be_read() {
    use_real_channels();
    let (profiler, _reports) = generic_channel::channel().unwrap();
    let service = SystemFontService::spawn(CrossProcessPaintApi::dummy(), ProfilerChan(profiler));

    let (sender, receiver) = ipc::channel::<GenericSender<SystemFontServiceMessage>>().unwrap();
    sender.send(service.0.clone()).unwrap();
    let wrong: GenericSender<u8> = receiver.to_opaque().to().recv().unwrap();
    wrong.send(255).unwrap();

    let (sender, answer) = generic_channel::channel().unwrap();
    service
        .0
        .send(SystemFontServiceMessage::Exit(sender))
        .unwrap();
    assert!(answer.try_recv_timeout(Duration::from_secs(20)).is_ok());
}

#[test]
fn pages_go_on_when_an_answer_about_fonts_is_lost() {
    use_real_channels();
    let (sender, messages) = generic_channel::channel().unwrap();
    // Loses the first answer about a key, and the first two about a family.
    let thread = thread::spawn(move || {
        let (mut keys, mut families) = (0, 0);
        while let Ok(message) = messages.recv() {
            match message {
                SystemFontServiceMessage::GetFontKey(_, answer) => {
                    keys += 1;
                    if keys > 1 {
                        answer.send(FontKey(IdNamespace(7), 7)).unwrap();
                    }
                }
                SystemFontServiceMessage::GetFontTemplates(_, _, answer) => {
                    families += 1;
                    if families > 2 {
                        answer.send(Vec::new()).unwrap();
                    }
                }
                _ => {}
            }
        }
        (keys, families)
    });

    let fonts = SystemFontServiceProxy::new(&SystemFontServiceProxySender(sender));
    let key = fonts.generate_font_key(TEST_PAINTER_ID);
    assert_eq!(key, Some(FontKey(IdNamespace(7), 7)));

    let family = SingleFontFamily::Generic(GenericFontFamily::SansSerif);
    let find = || fonts.find_matching_font_templates(None, &family);
    // Without an answer there is a pause, and then the next one asks again.
    assert!(find().is_none());
    assert!(find().is_none());
    thread::sleep(Duration::from_millis(1100));
    assert!(find().is_some());
    assert!(find().is_some());
    drop(fonts);
    // The lost answer isn't kept, but the empty one that came is.
    assert_eq!(thread.join().unwrap(), (2, 3));
}
