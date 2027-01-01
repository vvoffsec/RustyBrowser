/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;
use std::thread;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use rustybrowser_media::echo::{Cleaner, Cleaning};
use rustybrowser_media::live::{Frame, Source, Track};
use script_bindings::reflector::reflect_dom_object;
use servo_base::generic_channel::{self, GenericReceiver};
use servo_constellation_traits::{
    CaptureError, Captured, Device, ScriptToConstellationMessage,
};
use servo_media::streams::MediaStreamType;

use crate::dom::bindings::codegen::Bindings::MediaDeviceInfoBinding::MediaDeviceKind;
use crate::dom::bindings::codegen::Bindings::MediaDevicesBinding::{
    MediaDevicesMethods, MediaStreamConstraints, MediaTrackSupportedConstraints,
};
use crate::dom::bindings::codegen::Bindings::PermissionStatusBinding::{
    PermissionName, PermissionState,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::{
    BooleanOrConstrainBooleanParameters as ConstrainBoolean, BooleanOrMediaTrackConstraints,
    ClampedUnsignedLongOrConstrainULongRange as ConstrainULong,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::mediadeviceinfo::MediaDeviceInfo;
use crate::dom::mediastream::MediaStream;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::permissions::{descriptor_permission_state, request_permission_to_use};
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct MediaDevices {
    eventtarget: EventTarget,
}

impl MediaDevices {
    pub(crate) fn new_inherited() -> MediaDevices {
        MediaDevices {
            eventtarget: EventTarget::new_inherited(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<MediaDevices> {
        reflect_dom_object(cx, Box::new(MediaDevices::new_inherited()), global)
    }

    /// Turns on what the person has allowed.
    fn capture(
        &self,
        cx: &mut JSContext,
        devices: Vec<Device>,
        cleaning: Cleaning,
        promise: TrustedPromise,
    ) {
        let global = self.global();
        let to_browser = global.script_to_constellation_chan().clone();
        let tasks = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let mut receivers = vec![];
        for device in devices {
            let Some((sender, receiver)) = generic_channel::channel() else {
                return promise.root(cx).reject_error(cx, Error::Abort(None));
            };
            let _ = to_browser.send(ScriptToConstellationMessage::Capture(device, sender));
            receivers.push((device, receiver));
        }
        let this = Trusted::new(self);
        let run = move || {
            let started = begin(receivers, cleaning);
            tasks.queue(task!(give_stream: move |cx| {
                let promise = promise.root(cx);
                match started {
                    Ok(sources) => {
                        let stream = this.root().make_stream(cx, sources);
                        promise.resolve_native(cx, &stream);
                    },
                    Err(error) => promise.reject_error(cx, error),
                }
            }));
        };
        let _ = thread::Builder::new().spawn(run);
    }

    fn make_stream(
        &self,
        cx: &mut JSContext,
        sources: Vec<(Device, Arc<Source>)>,
    ) -> DomRoot<MediaStream> {
        let global = self.global();
        let stream = MediaStream::new(cx, &global);
        for (device, source) in sources {
            let track = Track::new(&source);
            let track = MediaStreamTrack::new(cx, &global, track, label(device));
            stream.add_track(&track);
        }
        stream
    }
}

/// The real name could tell people apart.
fn label(device: Device) -> &'static str {
    match device {
        Device::Camera(..) => "Camera",
        Device::Microphone => "Microphone",
    }
}

/// Waits until all of them work. They end together with their sources.
fn begin(
    receivers: Vec<(Device, GenericReceiver<Captured>)>,
    cleaning: Cleaning,
) -> Result<Vec<(Device, Arc<Source>)>, Error> {
    for (_, receiver) in &receivers {
        let error = match receiver.recv() {
            Ok(Captured::Started) => continue,
            Ok(Captured::Failed(error)) => error,
            Ok(_) | Err(_) => CaptureError::Busy,
        };
        return Err(match error {
            CaptureError::NotAllowed => Error::NotAllowed(None),
            CaptureError::Missing => Error::NotFound(None),
            CaptureError::Busy => Error::NotReadable(None),
        });
    }
    let sources = receivers.into_iter().map(|(device, receiver)| {
        let source = Source::new(match device {
            Device::Camera(..) => MediaStreamType::Video,
            Device::Microphone => MediaStreamType::Audio,
        });
        let weak = Arc::downgrade(&source);
        let _ = thread::Builder::new().spawn(move || {
            let mut cleaner = match device {
                Device::Microphone => Cleaner::new(cleaning),
                Device::Camera(..) => None,
            };
            loop {
                let captured = receiver.recv();
                // Once the page has stopped all tracks, the browser process notices that nobody
                // listens any more.
                let Some(source) = weak.upgrade() else { return };
                match captured {
                    Ok(Captured::Sound { heard, played }) => {
                        let samples = match &mut cleaner {
                            Some(cleaner) => cleaner.clean(&heard, &played),
                            None => heard,
                        };
                        let both: Vec<_> = samples.into_iter().map(|sample| [sample; 2]).collect();
                        source.push_sound(&both);
                    },
                    Ok(Captured::Picture {
                        width,
                        height,
                        pixels,
                        taken,
                    }) => {
                        source.push_picture(&Frame {
                            width,
                            height,
                            pixels: pixels.into_arc_vec(),
                        });
                        let _ = taken.send(());
                    },
                    Ok(Captured::Started) => {},
                    Ok(Captured::Failed(_)) | Err(_) => return source.end(),
                }
            }
        });
        (device, source)
    });
    Ok(sources.collect())
}

fn is_wanted(constraints: &BooleanOrMediaTrackConstraints) -> bool {
    !matches!(constraints, BooleanOrMediaTrackConstraints::Boolean(false))
}

/// A website can want the sound as it is, such as for music.
fn cleaning(constraints: &BooleanOrMediaTrackConstraints) -> Cleaning {
    let wishes = match constraints {
        BooleanOrMediaTrackConstraints::MediaTrackConstraints(wishes) => Some(&wishes.parent),
        BooleanOrMediaTrackConstraints::Boolean(_) => None,
    };
    let is_wanted = |wish: Option<&ConstrainBoolean>| match wish {
        Some(ConstrainBoolean::Boolean(wish)) => *wish,
        Some(ConstrainBoolean::ConstrainBooleanParameters(wish)) => {
            wish.exact.or(wish.ideal).unwrap_or(true)
        },
        None => true,
    };
    Cleaning {
        echo: is_wanted(wishes.and_then(|it| it.echoCancellation.as_ref())),
        noise: is_wanted(wishes.and_then(|it| it.noiseSuppression.as_ref())),
        gain: is_wanted(wishes.and_then(|it| it.autoGainControl.as_ref())),
    }
}

/// The size that fits the wishes best. The browser process has the last word.
fn camera(constraints: &BooleanOrMediaTrackConstraints) -> Device {
    let BooleanOrMediaTrackConstraints::MediaTrackConstraints(wishes) = constraints else {
        return Device::Camera(640, 480);
    };
    let length = |wish: &Option<ConstrainULong>| match wish.as_ref()? {
        ConstrainULong::ClampedUnsignedLong(length) => Some(*length),
        ConstrainULong::ConstrainULongRange(range) => {
            let (least, most) = (range.parent.min, range.parent.max);
            range.exact.or(range.ideal).or(least).or(most)
        },
    };
    match (length(&wishes.parent.width), length(&wishes.parent.height)) {
        (Some(width), Some(height)) => Device::Camera(width, height),
        // Large pictures are usually wide.
        (Some(width), None) if width > 640 => Device::Camera(width, width / 16 * 9),
        (Some(width), None) => Device::Camera(width, width / 4 * 3),
        (None, Some(height)) if height > 480 => {
            Device::Camera((height / 9).saturating_mul(16), height)
        },
        (None, Some(height)) => Device::Camera((height / 3).saturating_mul(4), height),
        (None, None) => Device::Camera(640, 480),
    }
}

impl MediaDevicesMethods<crate::DomTypeHolder> for MediaDevices {
    // https://w3c.github.io/mediacapture-main/#dom-mediadevices-ondevicechange
    event_handler!(devicechange, GetOndevicechange, SetOndevicechange);

    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-getusermedia>
    fn GetUserMedia(
        &self,
        cx: &mut CurrentRealm,
        constraints: &MediaStreamConstraints,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let (mut devices, mut names) = (vec![], vec![]);
        if is_wanted(&constraints.audio) {
            devices.push(Device::Microphone);
            names.push(PermissionName::Microphone);
        }
        if is_wanted(&constraints.video) {
            devices.push(camera(&constraints.video));
            names.push(PermissionName::Camera);
        }
        if devices.is_empty() {
            let error = Error::Type(c"Neither sound nor video is asked for".to_owned());
            promise.reject_error(cx, error);
            return promise;
        }
        let global = self.global();
        if !global.as_window().Document().is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        }
        let cleaning = cleaning(&constraints.audio);
        let this = Trusted::new(self);
        let trusted = TrustedPromise::from(&promise);
        request_permission_to_use(&names, &global, move |cx, state| {
            if state == PermissionState::Granted {
                this.root().capture(cx, devices, cleaning, trusted);
            } else {
                trusted.root(cx).reject_error(cx, Error::NotAllowed(None));
            }
        });
        promise
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-getsupportedconstraints>
    fn GetSupportedConstraints(&self) -> MediaTrackSupportedConstraints {
        MediaTrackSupportedConstraints::empty()
    }

    /// Says the same on every computer, so that it can't tell people apart. Whether a device is really
    /// there shows once the person has allowed it.
    ///
    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-enumeratedevices>
    fn EnumerateDevices(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let devices = [
            (
                PermissionName::Microphone,
                MediaDeviceKind::Audioinput,
                "Microphone",
            ),
            (PermissionName::Camera, MediaDeviceKind::Videoinput, "Camera"),
        ];
        let mut infos = vec![];
        for (permission, kind, name) in devices {
            let state = descriptor_permission_state(permission, Some(&global));
            let (id, name) = if state == PermissionState::Granted {
                ("default", name)
            } else {
                ("", "")
            };
            infos.push(MediaDeviceInfo::new(cx, &global, id, kind, name, ""));
        }
        promise.resolve_native(cx, &infos);
        promise
    }
}
