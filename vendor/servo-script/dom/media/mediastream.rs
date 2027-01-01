/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use dom_struct::dom_struct;
use js::rust::HandleObject;
use rustybrowser_media::live::Track;
use script_bindings::cell::{DomRefCell, Ref};
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::streams::MediaStreamType;
use servo_media::streams::registry::MediaStreamId;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaStreamBinding::MediaStreamMethods;
use crate::dom::bindings::codegen::Bindings::MediaStreamTrackBinding::MediaStreamTrackMethods;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlmediaelement::{HTMLMediaElement, MediaElementWeakRef};
use crate::dom::media::mediastreamtrack::MediaStreamTrack;
use crate::dom::media::mediastreamtrackevent::MediaStreamTrackEvent;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct MediaStream {
    eventtarget: EventTarget,
    id: String,
    tracks: DomRefCell<Vec<Dom<MediaStreamTrack>>>,
    /// Those that play it, and some that no longer do.
    players: DomRefCell<Vec<MediaElementWeakRef>>,
}

impl MediaStream {
    fn new_inherited(id: String) -> MediaStream {
        MediaStream {
            eventtarget: EventTarget::new_inherited(),
            id,
            tracks: DomRefCell::new(vec![]),
            players: DomRefCell::new(vec![]),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
    ) -> DomRoot<MediaStream> {
        Self::new_with_proto(cx, global, None)
    }

    fn new_with_proto(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaStream> {
        let this = MediaStream::new_inherited(MediaStreamId::new().id().to_string());
        reflect_dom_object_with_proto(cx, Box::new(this), global, proto)
    }

    /// One of the other side of a call, with the name that it has there.
    pub(crate) fn with_id(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        id: &str,
    ) -> DomRoot<MediaStream> {
        let this = MediaStream::new_inherited(id.to_owned());
        reflect_dom_object_with_proto(cx, Box::new(this), global, None)
    }

    pub(crate) fn new_single(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        track: Arc<Track>,
    ) -> DomRoot<MediaStream> {
        let this = Self::new(cx, global);
        let track = MediaStreamTrack::new(cx, global, track, "");
        this.AddTrack(&track);
        this
    }

    pub(crate) fn get_tracks(&self) -> Ref<'_, [Dom<MediaStreamTrack>]> {
        Ref::map(self.tracks.borrow(), |tracks| &**tracks)
    }

    pub(crate) fn add_track(&self, track: &MediaStreamTrack) {
        self.tracks.borrow_mut().push(Dom::from_ref(track))
    }

    fn players(&self) -> Vec<DomRoot<HTMLMediaElement>> {
        let mut players = vec![];
        self.players.borrow_mut().retain(|player| {
            let player = player.root().filter(|it| it.is_playing(self));
            let is_there = player.is_some();
            players.extend(player);
            is_there
        });
        players
    }

    /// From now on, the element plays this.
    pub(crate) fn add_player(&self, player: &HTMLMediaElement) {
        if !self.players().iter().any(|it| &**it == player) {
            self.players.borrow_mut().push(MediaElementWeakRef::new(player));
        }
    }

    /// Lets those that play it know of its tracks, once the page's script has changed all of them.
    fn tell_players(&self) {
        if self.players().is_empty() {
            return;
        }
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(change_tracks: move |cx| {
                for player in this.root().players() {
                    player.follow_stream(cx);
                }
            }));
    }

    /// The other side of a call has added or removed it.
    ///
    /// <https://w3c.github.io/mediacapture-main/#track-set-update>
    pub(crate) fn change_track(
        &self,
        cx: &mut js::context::JSContext,
        track: &MediaStreamTrack,
        is_there: bool,
    ) {
        if self.tracks.borrow().iter().any(|it| it == &track) == is_there {
            return;
        }
        let name = if is_there {
            self.AddTrack(track);
            "addtrack"
        } else {
            self.RemoveTrack(track);
            "removetrack"
        };
        let global = self.global();
        let event =
            MediaStreamTrackEvent::new(cx, global.as_window(), None, Atom::from(name), track);
        event.upcast::<Event>().fire(cx, self.upcast());
    }
}

impl MediaStreamMethods<crate::DomTypeHolder> for MediaStream {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-constructor>
    fn Constructor(
        cx: &mut js::context::JSContext,
        global: &Window,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<MediaStream>> {
        Ok(MediaStream::new_with_proto(cx, &global.global(), proto))
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-constructor>
    fn Constructor_(
        cx: &mut js::context::JSContext,
        _: &Window,
        proto: Option<HandleObject>,
        stream: &MediaStream,
    ) -> Fallible<DomRoot<MediaStream>> {
        Ok(stream.clone_with_proto(cx, proto))
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-constructor>
    fn Constructor__(
        cx: &mut js::context::JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        tracks: Vec<DomRoot<MediaStreamTrack>>,
    ) -> Fallible<DomRoot<MediaStream>> {
        let new = MediaStream::new_with_proto(cx, &global.global(), proto);
        for track in tracks {
            // this is quadratic, but shouldn't matter much
            // if this becomes a problem we can use a hash map
            new.AddTrack(&track)
        }
        Ok(new)
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-id>
    fn Id(&self) -> DOMString {
        self.id.clone().into()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-active>
    fn Active(&self) -> bool {
        self.tracks.borrow().iter().any(|track| !track.track().has_stopped())
    }

    // https://w3c.github.io/mediacapture-main/#dom-mediastream-onaddtrack
    event_handler!(addtrack, GetOnaddtrack, SetOnaddtrack);

    // https://w3c.github.io/mediacapture-main/#dom-mediastream-onremovetrack
    event_handler!(removetrack, GetOnremovetrack, SetOnremovetrack);

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-gettracks>
    fn GetTracks(&self) -> Vec<DomRoot<MediaStreamTrack>> {
        self.tracks
            .borrow()
            .iter()
            .map(|x| DomRoot::from_ref(&**x))
            .collect()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-getaudiotracks>
    fn GetAudioTracks(&self) -> Vec<DomRoot<MediaStreamTrack>> {
        self.tracks
            .borrow()
            .iter()
            .filter(|x| x.ty() == MediaStreamType::Audio)
            .map(|x| DomRoot::from_ref(&**x))
            .collect()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-getvideotracks>
    fn GetVideoTracks(&self) -> Vec<DomRoot<MediaStreamTrack>> {
        self.tracks
            .borrow()
            .iter()
            .filter(|x| x.ty() == MediaStreamType::Video)
            .map(|x| DomRoot::from_ref(&**x))
            .collect()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-gettrackbyid>
    fn GetTrackById(&self, id: DOMString) -> Option<DomRoot<MediaStreamTrack>> {
        self.tracks
            .borrow()
            .iter()
            .find(|x| x.id().id().to_string() == id)
            .map(|x| DomRoot::from_ref(&**x))
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-addtrack>
    fn AddTrack(&self, track: &MediaStreamTrack) {
        let existing = self.tracks.borrow().iter().any(|x| x == &track);

        if existing {
            return;
        }
        self.add_track(track);
        self.tell_players();
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-removetrack>
    fn RemoveTrack(&self, track: &MediaStreamTrack) {
        self.tracks.borrow_mut().retain(|x| *x != track);
        self.tell_players();
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastream-clone>
    fn Clone(&self, cx: &mut js::context::JSContext) -> DomRoot<MediaStream> {
        let new = MediaStream::new(cx, &self.global());
        for track in self.GetTracks() {
            new.add_track(&track.Clone(cx));
        }
        new
    }
}

impl MediaStream {
    fn clone_with_proto(
        &self,
        cx: &mut js::context::JSContext,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaStream> {
        let new = MediaStream::new_with_proto(cx, &self.global(), proto);
        for track in &*self.tracks.borrow() {
            new.add_track(track)
        }
        new
    }
}
