//! Plays video and sound inside the locked-down page processes. Servo asks for a "backend" for
//! this, and its own one needs GStreamer, a large library in C with files of its own.

mod bare;
pub mod buffers;
pub mod calls;
pub mod camera;
pub mod decoders;
pub mod demux;
pub mod echo;
pub mod files;
pub mod graph;
pub mod kinds;
pub mod live;
pub mod loading;
pub mod microphone;
pub mod mp4;
#[cfg(target_os = "linux")]
pub mod openh264;
pub mod pictures;
pub mod player;
pub mod recorder;
pub mod sound;
pub mod sounds;
mod speakers;
pub mod system;
pub mod voice;
pub mod webm;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};

use servo_base::generic_channel::GenericCallback;
use servo_media::audio::context::{AudioContext, AudioContextOptions, ProcessingState};
use servo_media::audio::sink::AudioSinkError;
use servo_media::player::audio::AudioRenderer;
use servo_media::player::context::PlayerGLContext;
use servo_media::player::video::VideoFrameRenderer;
use servo_media::player::{Player, PlayerEvent, StreamType};
use servo_media::streams::capture::MediaTrackConstraintSet;
use servo_media::streams::device_monitor::MediaDeviceMonitor;
use servo_media::streams::registry::MediaStreamId;
use servo_media::streams::{MediaOutput, MediaSocket, MediaStreamType};
use servo_media::webrtc::{WebRtcController, WebRtcSignaller};
use servo_media::{Backend, ClientContextId, MediaInstance, ServoMedia, SupportsMediaType};
use servo_media_dummy::DummyBackend;

#[derive(Default)]
struct RustBackend {
    contexts: Mutex<Contexts>,
}

type Contexts = Vec<(ClientContextId, Weak<Mutex<AudioContext>>)>;

impl RustBackend {
    fn contexts(&self) -> MutexGuard<'_, Contexts> {
        self.contexts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Does something with those contexts of a page that the page has started.
    fn for_running_contexts(&self, page: &ClientContextId, action: impl Fn(&dyn MediaInstance)) {
        let contexts = self.contexts().clone();
        for (_, context) in contexts.iter().filter(|(owner, _)| owner == page) {
            let Some(context) = context.upgrade() else {
                continue;
            };
            let context = context.lock().unwrap_or_else(PoisonError::into_inner);
            if context.state() == ProcessingState::Running {
                action(&*context);
            }
        }
    }
}

/// Has to run before Servo starts, which would choose its own backend.
pub fn init() {
    voice::set_speakers(sounds::open);
    ServoMedia::init_with_backend(|| Box::<RustBackend>::default());
    ServoMedia::get();
}

/// Calls aren't supported. Pages get microphones from `live` and not from here, because the browser
/// process has to allow it.
impl Backend for RustBackend {
    fn create_player(
        &self,
        page: &ClientContextId,
        _: StreamType,
        events: GenericCallback<PlayerEvent>,
        renderer: Option<Arc<Mutex<dyn VideoFrameRenderer>>>,
        _: Option<Arc<Mutex<dyn AudioRenderer>>>,
        _: Box<dyn PlayerGLContext>,
    ) -> Arc<Mutex<dyn Player>> {
        Arc::new(Mutex::new(player::Player::new(
            *page, events, renderer, None, None,
        )))
    }

    fn can_play_type(&self, kind: &str) -> SupportsMediaType {
        kinds::support(kind)
    }

    fn create_audiostream(&self) -> MediaStreamId {
        DummyBackend.create_audiostream()
    }

    fn create_videostream(&self) -> MediaStreamId {
        DummyBackend.create_videostream()
    }

    fn create_stream_output(&self) -> Box<dyn MediaOutput> {
        DummyBackend.create_stream_output()
    }

    fn create_stream_and_socket(
        &self,
        kind: MediaStreamType,
    ) -> (Box<dyn MediaSocket>, MediaStreamId) {
        let source = live::Source::new(kind);
        let first = live::Track::new(&source);
        let id = first.id();
        (Box::new(live::Socket { source, first }), id)
    }

    fn create_audioinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        None
    }

    fn create_videoinput_stream(&self, _: MediaTrackConstraintSet) -> Option<MediaStreamId> {
        None
    }

    fn create_audio_context(
        &self,
        page: &ClientContextId,
        options: AudioContextOptions,
    ) -> Result<Arc<Mutex<AudioContext>>, AudioSinkError> {
        // It would say here that it's gone, but a weak pointer is enough for that.
        let (sender, _) = mpsc::channel();
        let sender = Arc::new(Mutex::new(sender));
        let context = AudioContext::new::<graph::Graph>(0, page, sender, options)?;
        let context = Arc::new(Mutex::new(context));
        let mut contexts = self.contexts();
        contexts.retain(|(_, context)| context.strong_count() > 0);
        contexts.push((*page, Arc::downgrade(&context)));
        Ok(context)
    }

    fn suspend(&self, page: &ClientContextId) {
        player::suspend_all(*page, true);
        self.for_running_contexts(page, |context| {
            let _ = context.suspend();
        });
    }

    fn resume(&self, page: &ClientContextId) {
        player::suspend_all(*page, false);
        self.for_running_contexts(page, |context| {
            let _ = context.resume();
        });
    }

    fn create_webrtc(&self, signaller: Box<dyn WebRtcSignaller>) -> WebRtcController {
        DummyBackend.create_webrtc(signaller)
    }

    fn get_device_monitor(&self) -> Box<dyn MediaDeviceMonitor> {
        DummyBackend.get_device_monitor()
    }
}
