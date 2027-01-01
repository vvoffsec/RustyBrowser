/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The page's side of a call. Which tracks and messages there should be is decided here, the work is
//! done in `rustybrowser_media::calls`.

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use rustc_hash::FxHashMap;
use rustybrowser_media::calls::sdp::{self, Kind, Line};
use rustybrowser_media::calls::{
    Call, ChannelConfig, Connection, Direction, Event as CallEvent, Flow, Reliability, Trouble,
    Wish,
};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_constellation_traits::ScriptToConstellationMessage;
use servo_media::streams::MediaStreamType;
use stylo_atoms::Atom;
use url::Url;

use crate::dom::bindings::codegen::Bindings::MediaStreamBinding::MediaStreamMethods;
use crate::dom::bindings::codegen::Bindings::RTCDataChannelBinding::RTCDataChannelInit;
use crate::dom::bindings::codegen::Bindings::RTCIceCandidateBinding::RTCIceCandidateInit;
use crate::dom::bindings::codegen::Bindings::RTCPeerConnectionBinding::{
    RTCAnswerOptions, RTCBundlePolicy, RTCConfiguration, RTCIceConnectionState,
    RTCIceGatheringState, RTCIceServer, RTCIceTransportPolicy, RTCOfferOptions,
    RTCPeerConnectionMethods, RTCPeerConnectionState, RTCRtcpMuxPolicy, RTCRtpTransceiverInit,
    RTCSignalingState,
};
use crate::dom::bindings::codegen::Bindings::RTCRtpTransceiverBinding::RTCRtpTransceiverDirection;
use crate::dom::bindings::codegen::Bindings::RTCSessionDescriptionBinding::{
    RTCLocalSessionDescriptionInit, RTCSdpType, RTCSessionDescriptionInit,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::{MediaStreamTrackOrString, StringOrStringSequence};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::mediastream::MediaStream;
use crate::dom::mediastreamtrack::MediaStreamTrack;
use crate::dom::rtcdatachannel::RTCDataChannel;
use crate::dom::rtcdatachannelevent::RTCDataChannelEvent;
use crate::dom::rtcicecandidate::RTCIceCandidate;
use crate::dom::rtcpeerconnectioniceevent::RTCPeerConnectionIceEvent;
use crate::dom::rtcrtpreceiver::RTCRtpReceiver;
use crate::dom::rtcrtpsender::{RTCRtpSender, kind_of};
use crate::dom::rtcrtptransceiver::RTCRtpTransceiver;
use crate::dom::rtcsessiondescription::RTCSessionDescription;
use crate::dom::rtcstatsreport::RTCStatsReport;
use crate::dom::rtctrackevent::RTCTrackEvent;
use crate::dom::security::csp::are_calls_blocked;
use crate::dom::window::Window;
use crate::dom::{Promise, RootedPromise};

/// One that helps to find a way to the other side.
struct Server {
    addresses: Vec<String>,
    user: Option<String>,
    password: Option<String>,
}

/// What the page has chosen for the way to the other side.
struct Settings {
    servers: Vec<Server>,
    policy: RTCIceTransportPolicy,
    bundle: RTCBundlePolicy,
    pool: u8,
}

/// What the page wanted when it made its last offer.
struct Offer {
    text: String,
    /// The names of the parts, in the order of the transceivers.
    mids: Vec<Option<String>>,
}

type Description = (RTCSdpType, String);

#[dom_struct]
pub(crate) struct RTCPeerConnection {
    eventtarget: EventTarget,
    #[no_trace]
    #[ignore_malloc_size_of = "Is in another crate"]
    call: Call,
    #[no_trace]
    #[ignore_malloc_size_of = "Small"]
    settings: DomRefCell<Settings>,
    #[no_trace]
    #[ignore_malloc_size_of = "Small"]
    last_offer: DomRefCell<Option<Offer>>,
    last_answer: DomRefCell<Option<String>>,
    signaling_state: Cell<RTCSignalingState>,
    gathering_state: Cell<RTCIceGatheringState>,
    ice_state: Cell<RTCIceConnectionState>,
    state: Cell<RTCPeerConnectionState>,
    is_encrypted: Cell<bool>,
    has_started: Cell<bool>,
    /// The names of this side that the page wants to replace, to find a new way.
    ///
    /// <https://w3c.github.io/webrtc-pc/#dfn-localicecredentialstoreplace>
    old_names: DomRefCell<Vec<String>>,
    /// The page has heard of it.
    is_negotiation_needed: Cell<bool>,
    /// Has to be looked at again once all operations are done.
    is_negotiation_open: Cell<bool>,
    /// How many wait. They run one after the other.
    operations: Cell<usize>,
    current_local: MutNullableDom<RTCSessionDescription>,
    pending_local: MutNullableDom<RTCSessionDescription>,
    current_remote: MutNullableDom<RTCSessionDescription>,
    pending_remote: MutNullableDom<RTCSessionDescription>,
    transceivers: DomRefCell<Vec<Dom<RTCRtpTransceiver>>>,
    /// Those of the other side.
    streams: DomRefCell<Vec<Dom<MediaStream>>>,
    /// Those that aren't closed, by their numbers in the call.
    channels: DomRefCell<FxHashMap<usize, Dom<RTCDataChannel>>>,
}

fn wrong_state(text: &str) -> Error {
    Error::InvalidState(Some(text.to_owned()))
}

fn explain(trouble: Trouble) -> Error {
    match trouble {
        Trouble::Order(text) => wrong_state(text),
        Trouble::Content(text) => Error::Operation(Some(text)),
    }
}

/// <https://w3c.github.io/webrtc-pc/#dfn-validate-an-ice-server-url>
fn read_server(server: &RTCIceServer) -> Fallible<Server> {
    let addresses: Vec<String> = match &server.urls {
        StringOrStringSequence::String(address) => vec![address.to_string()],
        StringOrStringSequence::StringSequence(addresses) => {
            addresses.iter().map(|address| address.to_string()).collect()
        },
    };
    if addresses.is_empty() {
        return Err(Error::Syntax(None));
    }
    for address in &addresses {
        let address = Url::parse(address).map_err(|_| Error::Syntax(None))?;
        match address.scheme() {
            "stun" | "stuns" => {},
            "turn" | "turns" if server.username.is_some() && server.credential.is_some() => {},
            "turn" | "turns" => return Err(Error::InvalidAccess(None)),
            _ => return Err(Error::Syntax(None)),
        }
    }
    Ok(Server {
        addresses,
        user: server.username.as_ref().map(|name| name.to_string()),
        password: server.credential.as_ref().map(|it| it.to_string()),
    })
}

fn read_settings(configuration: &RTCConfiguration) -> Fallible<Settings> {
    let servers = configuration.iceServers.iter().flatten();
    Ok(Settings {
        servers: servers.map(read_server).collect::<Fallible<_>>()?,
        policy: configuration.iceTransportPolicy,
        bundle: configuration.bundlePolicy,
        pool: configuration.iceCandidatePoolSize,
    })
}

fn turned(direction: Direction) -> Direction {
    sdp::direction(direction.is_receiving(), direction.is_sending())
}

fn find<'a>(lines: &'a [Line], mid: &str) -> Option<&'a Line> {
    lines.iter().find(|line| line.is(mid))
}

fn lines_of(description: &MutNullableDom<RTCSessionDescription>) -> Vec<Line> {
    description.get().map_or(vec![], |it| sdp::lines(&it.text()))
}

impl RTCPeerConnection {
    fn new(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        settings: Settings,
    ) -> DomRoot<RTCPeerConnection> {
        let this = RTCPeerConnection {
            eventtarget: EventTarget::new_inherited(),
            call: Default::default(),
            settings: DomRefCell::new(settings),
            last_offer: Default::default(),
            last_answer: Default::default(),
            signaling_state: Cell::new(RTCSignalingState::Stable),
            gathering_state: Cell::new(RTCIceGatheringState::New),
            ice_state: Cell::new(RTCIceConnectionState::New),
            state: Cell::new(RTCPeerConnectionState::New),
            is_encrypted: Cell::new(false),
            has_started: Cell::new(false),
            old_names: Default::default(),
            is_negotiation_needed: Cell::new(false),
            is_negotiation_open: Cell::new(false),
            operations: Cell::new(0),
            current_local: Default::default(),
            pending_local: Default::default(),
            current_remote: Default::default(),
            pending_remote: Default::default(),
            transceivers: Default::default(),
            streams: Default::default(),
            channels: Default::default(),
        };
        reflect_dom_object_with_proto(cx, Box::new(this), window, proto)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.signaling_state.get() == RTCSignalingState::Closed
    }

    fn check_open(&self) -> ErrorResult {
        if self.is_closed() {
            return Err(wrong_state("The connection is closed"));
        }
        Ok(())
    }

    pub(crate) fn call(&self) -> &Call {
        &self.call
    }

    fn fire(&self, cx: &mut JSContext, name: &'static str) {
        if !self.is_closed() {
            self.upcast::<EventTarget>()
                .fire_event(cx, Atom::from(name));
        }
    }

    fn transceivers(&self) -> Vec<DomRoot<RTCRtpTransceiver>> {
        let transceivers = self.transceivers.borrow();
        transceivers
            .iter()
            .map(|it| DomRoot::from_ref(&**it))
            .collect()
    }

    fn by_mid(&self, mid: &str) -> Option<DomRoot<RTCRtpTransceiver>> {
        let mut all = self.transceivers().into_iter();
        all.find(|it| it.mid().is_some_and(|it| it == mid))
    }

    pub(crate) fn has_stopped(&self, sender: &RTCRtpSender) -> bool {
        let transceivers = self.transceivers();
        let mut transceivers = transceivers.iter();
        !transceivers.any(|it| it.sender() == sender && it.wanted().is_some())
    }

    fn add_transceiver(
        &self,
        cx: &mut JSContext,
        kind: MediaStreamType,
        direction: RTCRtpTransceiverDirection,
        (is_from_track, is_from_offer): (bool, bool),
    ) -> DomRoot<RTCRtpTransceiver> {
        let new = RTCRtpTransceiver::new(cx, self, kind, direction, is_from_track, is_from_offer);
        self.transceivers.borrow_mut().push(Dom::from_ref(&*new));
        new
    }

    /// Runs this once all operations before it are done, and gives its result to the page.
    ///
    /// <https://w3c.github.io/webrtc-pc/#dfn-chain>
    fn operate(
        &self,
        realm: &mut CurrentRealm,
        action: impl FnOnce(&mut JSContext, &Self) -> Fallible<Option<Description>> + Send + 'static,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(realm);
        if let Err(error) = self.check_open() {
            promise.reject_error(realm, error);
            return promise;
        }
        self.operations.set(self.operations.get() + 1);
        let this = Trusted::new(self);
        let trusted = TrustedPromise::from(&promise);
        self.global()
            .task_manager()
            .networking_task_source()
            .queue(task!(change_call: move |cx| {
                let this = this.root();
                let promise = trusted.root(cx);
                if this.is_closed() {
                    return;
                }
                let result = action(cx, &this);
                this.operations.set(this.operations.get() - 1);
                if this.is_closed() {
                    return;
                }
                match result {
                    Ok(None) => promise.resolve_native(cx, &()),
                    Ok(Some((type_, sdp))) => {
                        let sdp = sdp.into();
                        promise.resolve_native(cx, &RTCSessionDescriptionInit { type_, sdp });
                    },
                    Err(error) => promise.reject_error(cx, error),
                }
                if this.operations.get() == 0 && this.is_negotiation_open.take() {
                    this.update_negotiation_needed();
                }
            }));
        promise
    }

    /// <https://w3c.github.io/webrtc-pc/#dfn-update-the-negotiation-needed-flag>
    pub(crate) fn update_negotiation_needed(&self) {
        if self.operations.get() > 0 {
            return self.is_negotiation_open.set(true);
        }
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .networking_task_source()
            .queue(task!(tell_negotiation_needed: move |cx| {
                let this = this.root();
                if this.operations.get() > 0 {
                    return this.is_negotiation_open.set(true);
                }
                if this.signaling_state.get() != RTCSignalingState::Stable {
                    return;
                }
                let is_needed = this.needs_negotiation();
                if is_needed && !this.is_negotiation_needed.replace(is_needed) {
                    this.fire(cx, "negotiationneeded");
                }
            }));
    }

    /// <https://w3c.github.io/webrtc-pc/#dfn-check-if-negotiation-is-needed>
    fn needs_negotiation(&self) -> bool {
        let local = lines_of(&self.current_local);
        let remote = lines_of(&self.current_remote);
        let has_offered = (self.current_local.get()).is_some_and(|it| it.kind() == RTCSdpType::Offer);
        let needs = |transceiver: &DomRoot<RTCRtpTransceiver>| {
            let Some(wanted) = transceiver.wanted() else {
                return transceiver.is_agreed() && !transceiver.is_stopped();
            };
            let Some(mid) = transceiver.mid() else {
                return true;
            };
            let (Some(local), Some(remote)) = (find(&local, &mid), find(&remote, &mid)) else {
                return true;
            };
            let sender = transceiver.sender();
            if wanted.is_sending() && local.direction.is_sending() {
                let (mut old, mut new) = (local.streams.clone(), sender.streams());
                old.sort();
                new.sort();
                if old != new {
                    return true;
                }
            }
            if has_offered {
                local.direction != wanted && turned(remote.direction) != wanted
            } else {
                local.direction != sdp::both(wanted, turned(remote.direction))
            }
        };
        self.wants_restart()
            || self.call.wants_messages()
            || self.transceivers().iter().any(needs)
    }

    /// Those that this side has for finding a way.
    fn names(&self) -> Vec<String> {
        let all = [self.current_local.get(), self.pending_local.get()];
        let names = all.iter().flatten();
        names.filter_map(|it| sdp::user(&it.text()).map(str::to_owned)).collect()
    }

    fn restart(&self) {
        *self.old_names.borrow_mut() = self.names();
    }

    fn wants_restart(&self) -> bool {
        !self.old_names.borrow().is_empty()
    }

    fn wishes(&self) -> Vec<Wish> {
        let transceivers = self.transceivers();
        let wishes = transceivers.iter().map(|transceiver| {
            let sender = transceiver.sender();
            Wish {
                mid: transceiver.mid(),
                is_sound: transceiver.kind() == MediaStreamType::Audio,
                direction: transceiver.wanted().unwrap_or(Direction::Inactive),
                streams: sender.streams(),
                track: sender.name().to_owned(),
                is_stopped: transceiver.wanted().is_none(),
            }
        });
        wishes.collect()
    }

    fn make_offer(&self) -> Fallible<Description> {
        match self.signaling_state.get() {
            RTCSignalingState::Stable => {},
            RTCSignalingState::Have_local_offer => {
                if let Some(offer) = &*self.last_offer.borrow() {
                    return Ok((RTCSdpType::Offer, offer.text.clone()));
                }
            },
            _ => return Err(wrong_state("The other side waits for an answer")),
        }
        let mut wishes = self.wishes();
        let text = self.call.create_offer(&mut wishes, self.wants_restart());
        let text = text.map_err(explain)?;
        *self.last_offer.borrow_mut() = Some(Offer {
            text: text.clone(),
            mids: wishes.into_iter().map(|wish| wish.mid).collect(),
        });
        Ok((RTCSdpType::Offer, text))
    }

    fn make_answer(&self) -> Fallible<Description> {
        if !matches!(
            self.signaling_state.get(),
            RTCSignalingState::Have_remote_offer | RTCSignalingState::Have_local_pranswer
        ) {
            return Err(wrong_state("There is no offer"));
        }
        let text = self.call.create_answer(&self.wishes());
        let text = text.map_err(explain)?;
        *self.last_answer.borrow_mut() = Some(text.clone());
        Ok((RTCSdpType::Answer, text))
    }

    /// What the other side gets is what the page sends, so the page can change it. This side goes by
    /// what it has made itself.
    fn set_local(
        &self,
        cx: &mut JSContext,
        type_: Option<RTCSdpType>,
        text: String,
    ) -> ErrorResult {
        let state = self.signaling_state.get();
        let type_ = type_.unwrap_or(match state {
            RTCSignalingState::Have_remote_offer | RTCSignalingState::Have_local_pranswer => {
                RTCSdpType::Answer
            },
            _ => RTCSdpType::Offer,
        });
        let text = match type_ {
            RTCSdpType::Rollback => {
                self.roll_back()?;
                self.fire(cx, "signalingstatechange");
                return Ok(());
            },
            RTCSdpType::Offer => {
                if !matches!(
                    state,
                    RTCSignalingState::Stable | RTCSignalingState::Have_local_offer
                ) {
                    return Err(wrong_state("The other side waits for an answer"));
                }
                if text.is_empty() {
                    self.make_offer()?.1
                } else {
                    text
                }
            },
            RTCSdpType::Answer | RTCSdpType::Pranswer => {
                if !matches!(
                    state,
                    RTCSignalingState::Have_remote_offer | RTCSignalingState::Have_local_pranswer
                ) {
                    return Err(wrong_state("There is no offer"));
                }
                if text.is_empty() {
                    self.make_answer()?.1
                } else {
                    text
                }
            },
        };
        let description =
            RTCSessionDescription::new(cx, self.global().as_window(), None, type_, text.into());
        match type_ {
            RTCSdpType::Offer => {
                let offer = self.last_offer.borrow();
                let Some(offer) = &*offer else {
                    return Err(Error::InvalidModification(None));
                };
                for (transceiver, mid) in self.transceivers().iter().zip(&offer.mids) {
                    transceiver.set_mid(mid.clone());
                }
                self.pending_local.set(Some(&description));
                self.signaling_state
                    .set(RTCSignalingState::Have_local_offer);
            },
            _ if self.last_answer.borrow().is_none() => {
                return Err(Error::InvalidModification(None));
            },
            RTCSdpType::Pranswer => {
                self.pending_local.set(Some(&description));
                self.signaling_state
                    .set(RTCSignalingState::Have_local_pranswer);
            },
            _ => {
                self.call.answered();
                self.current_local.set(Some(&description));
                self.current_remote
                    .set(self.pending_remote.get().as_deref());
                self.agree();
            },
        }
        self.start();
        if self.signaling_state.get() != state {
            self.fire(cx, "signalingstatechange");
        }
        Ok(())
    }

    fn set_remote(&self, cx: &mut JSContext, type_: RTCSdpType, text: String) -> ErrorResult {
        let state = self.signaling_state.get();
        let lines = match type_ {
            RTCSdpType::Rollback => {
                self.roll_back()?;
                self.fire(cx, "signalingstatechange");
                return Ok(());
            },
            RTCSdpType::Offer => {
                match state {
                    RTCSignalingState::Have_local_offer => self.roll_back()?,
                    RTCSignalingState::Stable | RTCSignalingState::Have_remote_offer => {},
                    _ => return Err(wrong_state("An answer is missing")),
                }
                let lines = self.call.take_offer(&text).map_err(explain)?;
                *self.last_answer.borrow_mut() = None;
                lines
            },
            _ => match state {
                RTCSignalingState::Have_local_offer => {
                    self.call.take_answer(&text).map_err(explain)?
                },
                RTCSignalingState::Have_remote_pranswer => sdp::lines(&text),
                _ => return Err(wrong_state("Nothing was offered")),
            },
        };
        let description =
            RTCSessionDescription::new(cx, self.global().as_window(), None, type_, text.into());
        match type_ {
            RTCSdpType::Offer => {
                self.pending_remote.set(Some(&description));
                self.signaling_state
                    .set(RTCSignalingState::Have_remote_offer);
                self.find_places(cx, &lines);
            },
            RTCSdpType::Pranswer => {
                self.pending_remote.set(Some(&description));
                self.signaling_state
                    .set(RTCSignalingState::Have_remote_pranswer);
            },
            _ => {
                self.current_remote.set(Some(&description));
                self.current_local.set(self.pending_local.get().as_deref());
                self.agree();
            },
        }
        if self.signaling_state.get() != state {
            self.fire(cx, "signalingstatechange");
        }
        self.look_at_tracks(cx, &lines);
        Ok(())
    }

    /// Gives up what was offered last.
    fn roll_back(&self) -> ErrorResult {
        match self.signaling_state.get() {
            RTCSignalingState::Have_local_offer | RTCSignalingState::Have_remote_offer => {},
            _ => return Err(wrong_state("There is no open offer")),
        }
        self.call.forget_offer();
        self.transceivers.borrow_mut().retain(|transceiver| {
            if !transceiver.is_agreed() {
                transceiver.set_mid(None);
            }
            // The page may have given it a track since then.
            transceiver.is_agreed()
                || !transceiver.is_from_offer()
                || transceiver.sender().track().is_some()
        });
        self.pending_local.set(None);
        self.pending_remote.set(None);
        *self.last_offer.borrow_mut() = None;
        self.signaling_state.set(RTCSignalingState::Stable);
        self.update_negotiation_needed();
        Ok(())
    }

    /// Finds or makes the transceivers for an offer of the other side.
    fn find_places(&self, cx: &mut JSContext, lines: &[Line]) {
        for line in lines.iter().filter(|line| !line.is_rejected) {
            let kind = match line.kind {
                Kind::Sound => MediaStreamType::Audio,
                Kind::Pictures => MediaStreamType::Video,
                _ => continue,
            };
            if self.by_mid(&line.mid).is_some() {
                continue;
            }
            let mut free = self.transceivers().into_iter();
            let transceiver = free.find(|it| it.is_free_for(kind)).unwrap_or_else(|| {
                let direction = RTCRtpTransceiverDirection::Recvonly;
                self.add_transceiver(cx, kind, direction, (false, true))
            });
            transceiver.set_mid(Some(line.mid.clone()));
        }
    }

    /// Both sides have the same descriptions now.
    fn agree(&self) {
        let (local, remote) = (lines_of(&self.current_local), lines_of(&self.current_remote));
        for transceiver in self.transceivers() {
            let Some(mid) = transceiver.mid() else {
                continue;
            };
            match (find(&local, &mid), find(&remote, &mid)) {
                (Some(local), Some(remote)) if !local.is_rejected && !remote.is_rejected => {
                    transceiver.agree(sdp::both(local.direction, turned(remote.direction)));
                },
                _ => transceiver.end(),
            }
        }
        self.transceivers
            .borrow_mut()
            .retain(|transceiver| !transceiver.is_stopped());
        self.pending_local.set(None);
        self.pending_remote.set(None);
        *self.last_offer.borrow_mut() = None;
        *self.last_answer.borrow_mut() = None;
        self.signaling_state.set(RTCSignalingState::Stable);
        let is_old = self.names().iter().any(|name| self.old_names.borrow().contains(name));
        if !is_old {
            self.old_names.borrow_mut().clear();
        }
        self.is_negotiation_needed.set(false);
        self.update_negotiation_needed();
        self.let_flow();
    }

    /// Lets the call know which tracks go where.
    pub(crate) fn let_flow(&self) {
        let flow = |transceiver: &DomRoot<RTCRtpTransceiver>| {
            let direction = transceiver.current()?;
            let sender = transceiver.sender();
            let receiver = transceiver.receiver();
            Some(Flow {
                mid: transceiver.mid()?,
                sends: direction.is_sending().then(|| sender.sending()).flatten(),
                receives: direction
                    .is_receiving()
                    .then(|| receiver.source().clone()),
            })
        };
        let flows = self.transceivers().iter().filter_map(flow).collect();
        self.call.let_flow(flows);
    }

    /// How well it goes, all of it or only what belongs to one track.
    pub(crate) fn count(
        &self,
        cx: &mut JSContext,
        is_wanted: Option<&dyn Fn(&RTCRtpTransceiver) -> bool>,
    ) -> RootedPromise {
        let transceivers = self.transceivers();
        let wanted = transceivers
            .iter()
            .filter(|it| is_wanted.is_none_or(|is_wanted| is_wanted(it)));
        let tracks: Vec<_> = wanted.map(|it| &**it).collect();
        let report = RTCStatsReport::new(cx, &self.global(), &self.call.numbers(), &tracks);
        let promise = Promise::new(cx, &self.global());
        promise.resolve_native(cx, &report);
        promise
    }

    /// Tells the page which tracks of the other side are new or gone.
    ///
    /// <https://w3c.github.io/webrtc-pc/#set-the-rtcsessiondescription>
    fn look_at_tracks(&self, cx: &mut JSContext, lines: &[Line]) {
        let mut new = vec![];
        for transceiver in self.transceivers() {
            let Some(mid) = transceiver.mid() else {
                continue;
            };
            let Some(line) = find(lines, &mid) else {
                continue;
            };
            let receiver = transceiver.receiver();
            if line.direction.is_sending() && !line.is_rejected {
                let streams: Vec<_> = (line.streams.iter())
                    .map(|name| self.stream(cx, name))
                    .collect();
                let old = receiver.set_streams(Some(&streams));
                for stream in old.iter().flatten().filter(|it| !streams.contains(it)) {
                    stream.change_track(cx, receiver.track(), false);
                }
                // The page can have removed the track from one where it was before.
                let was_there = |it: &DomRoot<_>| old.as_ref().is_some_and(|old| old.contains(it));
                for stream in streams.iter().filter(|it| !was_there(it)) {
                    stream.change_track(cx, receiver.track(), true);
                }
                if old.is_none() {
                    new.push((transceiver, streams));
                }
            } else {
                for stream in receiver.set_streams(None).iter().flatten() {
                    stream.change_track(cx, receiver.track(), false);
                }
                receiver.track().mute(cx, true);
            }
        }
        for (transceiver, streams) in new {
            if !self.is_closed() {
                let window = self.global();
                let event = RTCTrackEvent::new(cx, window.as_window(), &transceiver, &streams);
                event.upcast::<Event>().fire(cx, self.upcast());
            }
        }
    }

    fn stream(&self, cx: &mut JSContext, name: &str) -> DomRoot<MediaStream> {
        let known = (self.streams.borrow().iter())
            .find(|stream| stream.Id() == name)
            .map(|stream| DomRoot::from_ref(&**stream));
        known.unwrap_or_else(|| {
            let new = MediaStream::with_id(cx, &self.global(), name);
            self.streams.borrow_mut().push(Dom::from_ref(&*new));
            new
        })
    }

    /// Begins to look for a way, once there is something for the other side.
    fn start(&self) {
        if self.has_started.replace(true) {
            return;
        }
        let global = self.global();
        let window = global.as_window();
        let this = Trusted::new(self);
        let tasks = global
            .task_manager()
            .networking_task_source()
            .to_sendable();
        let mut tell = move |event| {
            let this = this.clone();
            tasks.queue(task!(tell_about_call: move |cx| {
                let this = this.root();
                if !this.is_closed() {
                    this.hear(cx, event);
                }
            }));
        };
        let is_relay = self.settings.borrow().policy == RTCIceTransportPolicy::Relay;
        if is_relay || are_calls_blocked(&window.Document().get_csp_list()) {
            return tell(CallEvent::Candidate(None));
        }
        let browser = global.script_to_constellation_chan();
        let open = move |sender| {
            let _ = browser.send(ScriptToConstellationMessage::OpenCall(sender));
        };
        let settings = self.settings.borrow();
        let servers = settings.servers.iter().flat_map(|it| it.addresses.clone());
        self.call.start(&servers.collect::<Vec<_>>(), open, tell);
    }

    fn hear(&self, cx: &mut JSContext, event: CallEvent) {
        match event {
            CallEvent::Candidate(Some(candidate)) => self.add_own_candidate(cx, candidate),
            CallEvent::Candidate(None) => {
                if self.gathering_state.get() != RTCIceGatheringState::Complete {
                    self.gathering_state.set(RTCIceGatheringState::Complete);
                    self.fire(cx, "icegatheringstatechange");
                    self.tell_candidate(cx, None);
                }
            },
            CallEvent::Connection(connection) => {
                let state = match connection {
                    Connection::New => RTCIceConnectionState::New,
                    Connection::Checking => RTCIceConnectionState::Checking,
                    Connection::Connected => RTCIceConnectionState::Connected,
                    Connection::Disconnected => RTCIceConnectionState::Disconnected,
                    Connection::Failed => RTCIceConnectionState::Failed,
                };
                if self.ice_state.replace(state) != state {
                    self.fire(cx, "iceconnectionstatechange");
                }
                self.look_at_state(cx);
            },
            CallEvent::Encrypted => {
                self.is_encrypted.set(true);
                self.look_at_state(cx);
            },
            CallEvent::NewChannel(number, config, id) => {
                let channel = RTCDataChannel::new(cx, self, number, config, Some(id));
                channel.set_open();
                self.keep_channel(number, &channel);
                let window = self.global();
                let event = RTCDataChannelEvent::new(
                    cx,
                    window.as_window(),
                    atom!("datachannel"),
                    false,
                    false,
                    &channel,
                );
                event.upcast::<Event>().fire(cx, self.upcast());
                channel.open(cx, id);
            },
            CallEvent::ChannelOpen(number, id) => {
                if let Some(channel) = self.channel(number) {
                    channel.open(cx, id);
                }
            },
            CallEvent::Message {
                channel,
                is_text,
                data,
            } => {
                if let Some(channel) = self.channel(channel) {
                    channel.hear(cx, is_text, data);
                }
            },
            CallEvent::ChannelLow(number) => {
                if let Some(channel) = self.channel(number) {
                    channel.tell_low(cx);
                }
            },
            CallEvent::ChannelClosed(number) => {
                let channel = self.channel(number);
                self.channels.borrow_mut().remove(&number);
                if let Some(channel) = channel {
                    channel.end(cx);
                }
            },
            CallEvent::Flows(mid) => {
                let transceiver = self.by_mid(&mid);
                if let Some(transceiver) =
                    transceiver.filter(|it| it.current().is_some_and(|it| it.is_receiving()))
                {
                    transceiver.receiver().track().mute(cx, false);
                }
            },
            CallEvent::Left => {},
        }
    }

    /// <https://w3c.github.io/webrtc-pc/#rtcpeerconnectionstate-enum>
    fn look_at_state(&self, cx: &mut JSContext) {
        let state = match self.ice_state.get() {
            RTCIceConnectionState::New => RTCPeerConnectionState::New,
            RTCIceConnectionState::Failed => RTCPeerConnectionState::Failed,
            RTCIceConnectionState::Disconnected => RTCPeerConnectionState::Disconnected,
            RTCIceConnectionState::Connected if self.is_encrypted.get() => {
                RTCPeerConnectionState::Connected
            },
            _ => RTCPeerConnectionState::Connecting,
        };
        if self.state.replace(state) != state {
            self.fire(cx, "connectionstatechange");
        }
    }

    fn add_own_candidate(&self, cx: &mut JSContext, candidate: String) {
        if self.gathering_state.get() == RTCIceGatheringState::New {
            self.gathering_state.set(RTCIceGatheringState::Gathering);
            self.fire(cx, "icegatheringstatechange");
        }
        let (mut mid, mut user) = (None, None);
        // Some pages wait for all candidates and then send the whole description.
        for slot in [&self.current_local, &self.pending_local] {
            if let Some(old) = slot.get() {
                let text = sdp::with_candidate(&old.text(), &candidate);
                mid = sdp::lines(&text).first().map(|line| line.mid.clone());
                user = sdp::user(&text).map(str::to_owned);
                let window = self.global();
                let window = window.as_window();
                let new = RTCSessionDescription::new(cx, window, None, old.kind(), text.into());
                slot.set(Some(&new));
            }
        }
        let window = self.global();
        let candidate = RTCIceCandidate::new(
            cx,
            window.as_window(),
            candidate.into(),
            mid.map(DOMString::from),
            Some(0),
            user.map(DOMString::from),
        );
        self.tell_candidate(cx, Some(&candidate));
    }

    fn tell_candidate(&self, cx: &mut JSContext, candidate: Option<&RTCIceCandidate>) {
        if self.is_closed() {
            return;
        }
        let window = self.global();
        let name = atom!("icecandidate");
        let event =
            RTCPeerConnectionIceEvent::new(cx, window.as_window(), name, candidate, None, true);
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    fn channel(&self, number: usize) -> Option<DomRoot<RTCDataChannel>> {
        let channels = self.channels.borrow();
        channels.get(&number).map(|it| DomRoot::from_ref(&**it))
    }

    fn keep_channel(&self, number: usize, channel: &RTCDataChannel) {
        (self.channels.borrow_mut()).insert(number, Dom::from_ref(channel));
    }

    fn add_remote_candidate(&self, text: &str, mid: Option<&str>, index: Option<u16>) -> ErrorResult {
        let remote = if self.pending_remote.get().is_some() {
            lines_of(&self.pending_remote)
        } else {
            lines_of(&self.current_remote)
        };
        if remote.is_empty() {
            return Err(wrong_state("The description of the other side is missing"));
        }
        let is_known = match (mid, index) {
            (Some(mid), _) => find(&remote, mid).is_some(),
            (None, Some(index)) => usize::from(index) < remote.len(),
            (None, None) => true,
        };
        if !is_known {
            let text = "The description of the other side has no such part";
            return Err(Error::Operation(Some(text.to_owned())));
        }
        self.call.add_candidate(text).map_err(explain)
    }
}

impl RTCPeerConnectionMethods<crate::DomTypeHolder> for RTCPeerConnection {
    /// <https://w3c.github.io/webrtc-pc/#dom-peerconnection>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        configuration: &RTCConfiguration,
    ) -> Fallible<DomRoot<RTCPeerConnection>> {
        let settings = read_settings(configuration)?;
        Ok(RTCPeerConnection::new(cx, window, proto, settings))
    }

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-icecandidate
    event_handler!(icecandidate, GetOnicecandidate, SetOnicecandidate);

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-onicecandidateerror
    event_handler!(
        icecandidateerror,
        GetOnicecandidateerror,
        SetOnicecandidateerror
    );

    // https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-ontrack
    event_handler!(track, GetOntrack, SetOntrack);

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-iceconnectionstatechange
    event_handler!(
        iceconnectionstatechange,
        GetOniceconnectionstatechange,
        SetOniceconnectionstatechange
    );

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-icegatheringstatechange
    event_handler!(
        icegatheringstatechange,
        GetOnicegatheringstatechange,
        SetOnicegatheringstatechange
    );

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-onconnectionstatechange
    event_handler!(
        connectionstatechange,
        GetOnconnectionstatechange,
        SetOnconnectionstatechange
    );

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-onnegotiationneeded
    event_handler!(
        negotiationneeded,
        GetOnnegotiationneeded,
        SetOnnegotiationneeded
    );

    // https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-signalingstatechange
    event_handler!(
        signalingstatechange,
        GetOnsignalingstatechange,
        SetOnsignalingstatechange
    );

    // https://www.w3.org/TR/webrtc/#dom-rtcpeerconnection-ondatachannel
    event_handler!(datachannel, GetOndatachannel, SetOndatachannel);

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-addicecandidate>
    fn AddIceCandidate(
        &self,
        realm: &mut CurrentRealm,
        candidate: &RTCIceCandidateInit,
    ) -> RootedPromise {
        let text = candidate.candidate.to_string();
        let mid = candidate.sdpMid.as_ref().map(|mid| mid.to_string());
        let index = candidate.sdpMLineIndex;
        if !text.is_empty() && mid.is_none() && index.is_none() {
            let promise = Promise::new_in_realm(realm);
            let error = c"one of sdpMid and sdpMLineIndex must be set".to_owned();
            promise.reject_error(realm, Error::Type(error));
            return promise;
        }
        self.operate(realm, move |_, this| {
            this.add_remote_candidate(&text, mid.as_deref(), index)?;
            Ok(None)
        })
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-createoffer>
    fn CreateOffer(&self, realm: &mut CurrentRealm, options: &RTCOfferOptions) -> RootedPromise {
        let kinds = [
            (options.offerToReceiveAudio, MediaStreamType::Audio),
            (options.offerToReceiveVideo, MediaStreamType::Video),
        ];
        let is_restart = options.iceRestart;
        self.operate(realm, move |cx, this| {
            // https://w3c.github.io/webrtc-pc/#legacy-configuration-extensions
            for (_, kind) in kinds.iter().filter(|(is_wanted, _)| *is_wanted == Some(true)) {
                let receives = |it: &DomRoot<RTCRtpTransceiver>| {
                    it.kind() == *kind && it.wanted().is_some_and(|it| it.is_receiving())
                };
                if !this.transceivers().iter().any(receives) {
                    let direction = RTCRtpTransceiverDirection::Recvonly;
                    this.add_transceiver(cx, *kind, direction, (false, false));
                }
            }
            if is_restart {
                this.restart();
            }
            this.make_offer().map(Some)
        })
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-createanswer>
    fn CreateAnswer(&self, realm: &mut CurrentRealm, _: &RTCAnswerOptions) -> RootedPromise {
        self.operate(realm, |_, this| this.make_answer().map(Some))
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-setlocaldescription>
    fn SetLocalDescription(
        &self,
        realm: &mut CurrentRealm,
        description: &RTCLocalSessionDescriptionInit,
    ) -> RootedPromise {
        let (type_, text) = (description.type_, description.sdp.to_string());
        self.operate(realm, move |cx, this| {
            this.set_local(cx, type_, text)?;
            Ok(None)
        })
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-setremotedescription>
    fn SetRemoteDescription(
        &self,
        realm: &mut CurrentRealm,
        description: &RTCSessionDescriptionInit,
    ) -> RootedPromise {
        let (type_, text) = (description.type_, description.sdp.to_string());
        self.operate(realm, move |cx, this| {
            this.set_remote(cx, type_, text)?;
            Ok(None)
        })
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-localdescription>
    fn GetLocalDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        self.pending_local.get().or_else(|| self.current_local.get())
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-currentlocaldescription>
    fn GetCurrentLocalDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        self.current_local.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-pendinglocaldescription>
    fn GetPendingLocalDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        self.pending_local.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-remotedescription>
    fn GetRemoteDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        (self.pending_remote.get()).or_else(|| self.current_remote.get())
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-currentremotedescription>
    fn GetCurrentRemoteDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        self.current_remote.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-pendingremotedescription>
    fn GetPendingRemoteDescription(&self) -> Option<DomRoot<RTCSessionDescription>> {
        self.pending_remote.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-icegatheringstate>
    fn IceGatheringState(&self) -> RTCIceGatheringState {
        self.gathering_state.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-iceconnectionstate>
    fn IceConnectionState(&self) -> RTCIceConnectionState {
        self.ice_state.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-signalingstate>
    fn SignalingState(&self) -> RTCSignalingState {
        self.signaling_state.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-connectionstate>
    fn ConnectionState(&self) -> RTCPeerConnectionState {
        self.state.get()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-cantrickleicecandidates>
    fn GetCanTrickleIceCandidates(&self) -> Option<bool> {
        let remote = self.GetRemoteDescription()?;
        Some(remote.text().contains("a=ice-options:trickle"))
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-restartice>
    fn RestartIce(&self) {
        if !self.is_closed() {
            self.restart();
            self.update_negotiation_needed();
        }
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-getconfiguration>
    fn GetConfiguration(&self) -> RTCConfiguration {
        let settings = self.settings.borrow();
        let servers = settings.servers.iter().map(|server| {
            let addresses = server.addresses.iter().cloned().map(DOMString::from);
            RTCIceServer {
                urls: StringOrStringSequence::StringSequence(addresses.collect()),
                username: server.user.clone().map(DOMString::from),
                credential: server.password.clone().map(DOMString::from),
            }
        });
        RTCConfiguration {
            iceServers: Some(servers.collect()),
            iceTransportPolicy: settings.policy,
            bundlePolicy: settings.bundle,
            rtcpMuxPolicy: RTCRtcpMuxPolicy::Require,
            iceCandidatePoolSize: settings.pool,
        }
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-setconfiguration>
    fn SetConfiguration(&self, configuration: &RTCConfiguration) -> ErrorResult {
        self.check_open()?;
        let new = read_settings(configuration)?;
        if new.bundle != self.settings.borrow().bundle {
            return Err(Error::InvalidModification(None));
        }
        *self.settings.borrow_mut() = new;
        Ok(())
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-getstats>
    fn GetStats(&self, cx: &mut JSContext, track: Option<&MediaStreamTrack>) -> RootedPromise {
        let Some(track) = track else {
            return self.count(cx, None);
        };
        let is_it = |it: &RTCRtpTransceiver| {
            it.receiver().track() == track || it.sender().track().is_some_and(|it| *it == *track)
        };
        if self.transceivers().iter().any(|it| is_it(it)) {
            return self.count(cx, Some(&is_it));
        }
        let promise = Promise::new(cx, &self.global());
        promise.reject_error(cx, Error::InvalidAccess(None));
        promise
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-close>
    fn Close(&self) {
        if self.signaling_state.replace(RTCSignalingState::Closed) == RTCSignalingState::Closed {
            return;
        }
        self.ice_state.set(RTCIceConnectionState::Closed);
        self.state.set(RTCPeerConnectionState::Closed);
        self.call.close();
        for transceiver in self.transceivers() {
            transceiver.end();
        }
        for (_, channel) in self.channels.take() {
            channel.forget();
        }
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-getsenders>
    fn GetSenders(&self) -> Vec<DomRoot<RTCRtpSender>> {
        let transceivers = self.transceivers();
        let senders = transceivers.iter().map(|it| DomRoot::from_ref(it.sender()));
        senders.collect()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-getreceivers>
    fn GetReceivers(&self) -> Vec<DomRoot<RTCRtpReceiver>> {
        let transceivers = self.transceivers();
        let receivers = transceivers
            .iter()
            .map(|it| DomRoot::from_ref(it.receiver()));
        receivers.collect()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-gettransceivers>
    fn GetTransceivers(&self) -> Vec<DomRoot<RTCRtpTransceiver>> {
        self.transceivers()
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-addtrack>
    fn AddTrack(
        &self,
        cx: &mut JSContext,
        track: &MediaStreamTrack,
        streams: &[&MediaStream],
    ) -> Fallible<DomRoot<RTCRtpSender>> {
        self.check_open()?;
        let transceivers = self.transceivers();
        let has_track = |it: &DomRoot<RTCRtpTransceiver>| {
            it.sender().track().is_some_and(|it| &*it == track)
        };
        if transceivers.iter().any(has_track) {
            return Err(Error::InvalidAccess(None));
        }
        let mut free = transceivers.into_iter().filter(|it| {
            // The other side would see a new track in place of one that has ended for it.
            let was_sending = it.current().is_some_and(|it| it.is_sending());
            it.kind() == track.ty() && it.sender().track().is_none() && !was_sending
        });
        let (transceiver, direction) = free
            .find_map(|it| it.wanted().map(|direction| (it, direction)))
            .unwrap_or_else(|| {
                let direction = RTCRtpTransceiverDirection::Sendrecv;
                let new = self.add_transceiver(cx, track.ty(), direction, (true, false));
                (new, Direction::SendRecv)
            });
        transceiver.want(sdp::direction(true, direction.is_receiving()));
        let sender = transceiver.sender();
        sender.set_track(Some(track));
        sender.set_streams(streams.iter().copied());
        self.update_negotiation_needed();
        Ok(DomRoot::from_ref(sender))
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-removetrack>
    fn RemoveTrack(&self, sender: &RTCRtpSender) -> ErrorResult {
        self.check_open()?;
        let mut transceivers = self.transceivers().into_iter();
        let Some(transceiver) = transceivers.find(|it| it.sender() == sender) else {
            return Err(Error::InvalidAccess(None));
        };
        if let Some(direction) = transceiver.wanted()
            && sender.track().is_some()
        {
            sender.set_track(None);
            transceiver.want(sdp::direction(false, direction.is_receiving()));
            self.let_flow();
            self.update_negotiation_needed();
        }
        Ok(())
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-rtcpeerconnection-addtransceiver>
    fn AddTransceiver(
        &self,
        cx: &mut JSContext,
        track_or_kind: MediaStreamTrackOrString,
        init: &RTCRtpTransceiverInit,
    ) -> Fallible<DomRoot<RTCRtpTransceiver>> {
        let (kind, track) = match &track_or_kind {
            MediaStreamTrackOrString::MediaStreamTrack(track) => (track.ty(), Some(&**track)),
            MediaStreamTrackOrString::String(name) => {
                let error = || Error::Type(c"There are only audio and video".to_owned());
                (kind_of(name).ok_or_else(error)?, None)
            },
        };
        self.check_open()?;
        if init.direction == RTCRtpTransceiverDirection::Stopped {
            return Err(Error::Type(c"It can't begin with that".to_owned()));
        }
        let new = self.add_transceiver(cx, kind, init.direction, (false, false));
        let sender = new.sender();
        sender.set_track(track);
        sender.set_streams(init.streams.iter().map(|stream| &**stream));
        // Those with several sizes of the same pictures get one.
        if let Some(encoding) = init.sendEncodings.last() {
            sender.set_encoding(encoding)?;
        }
        self.update_negotiation_needed();
        Ok(new)
    }

    /// <https://w3c.github.io/webrtc-pc/#dom-peerconnection-createdatachannel>
    fn CreateDataChannel(
        &self,
        cx: &mut JSContext,
        label: USVString,
        init: &RTCDataChannelInit,
    ) -> Fallible<DomRoot<RTCDataChannel>> {
        self.check_open()?;
        const LONGEST: usize = u16::MAX as usize;
        let id = init.id.filter(|_| init.negotiated);
        if label.len() > LONGEST
            || init.protocol.len() > LONGEST
            || (init.negotiated && id.is_none_or(|id| id == u16::MAX))
        {
            return Err(Error::Type(c"The name or the number doesn't fit".to_owned()));
        }
        let reliability = match (init.maxPacketLifeTime, init.maxRetransmits) {
            (None, None) => Reliability::Reliable,
            (Some(lifetime), None) => Reliability::MaxPacketLifetime { lifetime },
            (None, Some(retransmits)) => Reliability::MaxRetransmits { retransmits },
            (Some(_), Some(_)) => {
                let text = c"Only one of maxPacketLifeTime and maxRetransmits can be set";
                return Err(Error::Type(text.to_owned()));
            },
        };
        let config = ChannelConfig {
            label: label.0,
            ordered: init.ordered,
            reliability,
            negotiated: id,
            protocol: init.protocol.0.clone(),
        };
        let Some(number) = self.call.add_channel(config.clone()) else {
            let text = "Another channel has this id".to_owned();
            return Err(Error::Operation(Some(text)));
        };
        let channel = RTCDataChannel::new(cx, self, number, config, id);
        self.keep_channel(number, &channel);
        self.update_negotiation_needed();
        Ok(channel)
    }

    /// <https://w3c.github.io/webrtc-pc/#legacy-interface-extensions>
    fn AddStream(&self, cx: &mut JSContext, stream: &MediaStream) -> ErrorResult {
        for track in stream.GetTracks() {
            self.AddTrack(cx, &track, &[stream])?;
        }
        Ok(())
    }
}
