/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::net::IpAddr;
use std::time::{Duration, Instant};

use dom_struct::dom_struct;
use indexmap::IndexMap;
use js::context::JSContext;
use rustybrowser_media::calls::Numbers;
use rustybrowser_media::calls::sockets::is_made_up;
use script_bindings::cell::DomRefCell;
use script_bindings::like::Maplike;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_media::streams::MediaStreamType;

use crate::dom::bindings::codegen::Bindings::PerformanceBinding::PerformanceMethods;
use crate::dom::bindings::codegen::Bindings::RTCStatsReportBinding::{
    RTCStats, RTCStatsReportMethods,
};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;
use crate::dom::rtcrtpsender::codec;
use crate::dom::rtcrtptransceiver::RTCRtpTransceiver;
use crate::maplike;

/// How well a call goes.
///
/// <https://w3c.github.io/webrtc-pc/#rtcstatsreport-object>
#[dom_struct]
pub(crate) struct RTCStatsReport {
    reflector_: Reflector,
    #[custom_trace]
    internal: DomRefCell<IndexMap<DOMString, RTCStats>>,
}

const TRANSPORT: &str = "transport";
const WAY: &str = "way";

fn text(text: impl Into<String>) -> Option<DOMString> {
    Some(DOMString::from(text.into()))
}

fn number(number: impl Into<f64>) -> Option<Finite<f64>> {
    Finite::new(number.into())
}

/// A page sees time pass in the same steps everywhere.
fn time(milliseconds: f64) -> Option<Finite<f64>> {
    number((milliseconds * 10.).floor() / 10.)
}

/// In seconds.
fn length(time_passed: Duration) -> Option<Finite<f64>> {
    number((time_passed.as_micros() / 100) as f64 / 10_000.)
}

fn name_of(kind: MediaStreamType) -> &'static str {
    match kind {
        MediaStreamType::Audio => "audio",
        MediaStreamType::Video => "video",
    }
}

impl RTCStatsReport {
    /// Only has those tracks.
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        numbers: &Numbers,
        transceivers: &[&RTCRtpTransceiver],
    ) -> DomRoot<Self> {
        let performance = global.performance(cx);
        let now = *performance.TimeOrigin() + *performance.Now();
        let mut map = IndexMap::new();
        let mut add = |kind: &str, id: String, at: Instant, stats: RTCStats| {
            let stats = RTCStats {
                id: text(&*id),
                type_: text(kind),
                timestamp: time(now - at.elapsed().as_secs_f64() * 1000.),
                ..stats
            };
            map.insert(DOMString::from(id), stats);
        };
        for transceiver in transceivers {
            let Some(mid) = transceiver.mid() else {
                continue;
            };
            let name = name_of(transceiver.kind());
            let coded = codec(transceiver.kind());
            let rate = f64::from(coded.clockRate);
            let is_sound = transceiver.kind() == MediaStreamType::Audio;
            let [source, coding] = ["source", "codec"].map(|it| format!("{it}-{name}-{mid}"));
            let [sending, hearing] = ["sent", "received"].map(|it| format!("{it}-{name}-{mid}"));
            let remote = format!("remote-{sending}");
            let common = || RTCStats {
                kind: text(name),
                mid: text(&*mid),
                transportId: text(TRANSPORT),
                codecId: text(&*coding),
                ..RTCStats::empty()
            };
            let sent = numbers.sent.iter().find(|it| *it.0.mid == *mid);
            let received = numbers.received.iter().find(|it| *it.0.mid == *mid);
            if let Some((sent, count, rate_now)) = sent {
                let (width, height) = count.size;
                let stats = RTCStats {
                    packetsSent: Some(sent.packets),
                    bytesSent: Some(sent.bytes),
                    nackCount: Some(sent.nacks),
                    pliCount: Some(sent.plis),
                    firCount: Some(sent.firs),
                    targetBitrate: number(*rate_now),
                    framesEncoded: (!is_sound).then_some(count.pictures),
                    framesSent: (!is_sound).then_some(count.pictures),
                    frameWidth: (!is_sound).then_some(width),
                    frameHeight: (!is_sound).then_some(height),
                    mediaSourceId: text(&*source),
                    remoteId: sent.remote.as_ref().and_then(|_| text(&*remote)),
                    ..common()
                };
                add("outbound-rtp", sending.clone(), sent.timestamp, stats);
                let track = transceiver.sender().track();
                let stats = RTCStats {
                    kind: text(name),
                    trackIdentifier: track.and_then(|it| text(it.id().id().to_string())),
                    audioLevel: is_sound.then(|| number(count.loudness)).flatten(),
                    ..RTCStats::empty()
                };
                add("media-source", source, sent.timestamp, stats);
                if let Some(seen) = &sent.remote {
                    let stats = RTCStats {
                        localId: text(&*sending),
                        packetsLost: Some(seen.packets_lost),
                        jitter: number(f64::from(seen.jitter) / rate),
                        fractionLost: sent.loss.and_then(number),
                        roundTripTime: sent.rtt.and_then(length),
                        ..common()
                    };
                    add("remote-inbound-rtp", remote, sent.timestamp, stats);
                }
            }
            if let Some((received, count)) = received {
                let (width, height) = count.size;
                let track = transceiver.receiver().track();
                let stats = RTCStats {
                    trackIdentifier: text(track.id().id().to_string()),
                    packetsReceived: Some(received.packets),
                    packetsLost: Some(count.lost),
                    bytesReceived: Some(received.bytes),
                    nackCount: Some(received.nacks),
                    pliCount: Some(received.plis),
                    firCount: Some(received.firs),
                    jitter: number(f64::from(received.jitter) / rate),
                    audioLevel: is_sound.then(|| number(count.loudness)).flatten(),
                    framesReceived: (!is_sound).then_some(count.pictures),
                    framesDecoded: (!is_sound).then_some(count.pictures),
                    frameWidth: (!is_sound).then_some(width),
                    frameHeight: (!is_sound).then_some(height),
                    ..common()
                };
                add("inbound-rtp", hearing, received.timestamp, stats);
            }
            if sent.is_some() || received.is_some() {
                let stats = RTCStats {
                    transportId: text(TRANSPORT),
                    mimeType: Some(coded.mimeType),
                    payloadType: Some(if is_sound { 111 } else { 96 }),
                    clockRate: Some(coded.clockRate),
                    channels: coded.channels.map(u32::from),
                    ..RTCStats::empty()
                };
                add("codec", coding, Instant::now(), stats);
            }
        }
        if let Some(all) = &numbers.all {
            let way = all.selected_candidate_pair.as_ref();
            let stats = RTCStats {
                bytesSent: Some(all.peer_bytes_tx),
                bytesReceived: Some(all.peer_bytes_rx),
                dtlsState: text("connected"),
                selectedCandidatePairId: way.and_then(|_| text(WAY)),
                ..RTCStats::empty()
            };
            add("transport", TRANSPORT.into(), all.timestamp, stats);
            if let Some(way) = way {
                let stats = RTCStats {
                    transportId: text(TRANSPORT),
                    localCandidateId: text("local"),
                    remoteCandidateId: text("remote"),
                    state: text("succeeded"),
                    nominated: Some(true),
                    bytesSent: Some(all.peer_bytes_tx),
                    bytesReceived: Some(all.peer_bytes_rx),
                    currentRoundTripTime: way.current_round_trip_time.and_then(length),
                    totalRoundTripTime: length(way.total_round_trip_time),
                    responsesReceived: Some(way.responses_received),
                    availableOutgoingBitrate: all.bwe_tx.and_then(|it| number(it.as_f64())),
                    ..RTCStats::empty()
                };
                add("candidate-pair", WAY.into(), all.timestamp, stats);
                // The addresses stay out of this, because the page may not know them yet.
                for (kind, id, end) in [
                    ("local-candidate", "local", &way.local),
                    ("remote-candidate", "remote", &way.remote),
                ] {
                    let is_direct = match end.addr.ip() {
                        IpAddr::V4(address) => address.is_private() || is_made_up(address.into()),
                        IpAddr::V6(_) => true,
                    };
                    let stats = RTCStats {
                        transportId: text(TRANSPORT),
                        candidateType: text(if is_direct { "host" } else { "srflx" }),
                        protocol: text("udp"),
                        ..RTCStats::empty()
                    };
                    add(kind, id.into(), all.timestamp, stats);
                }
            }
        }
        let this = Self {
            reflector_: Reflector::new(),
            internal: DomRefCell::new(map),
        };
        reflect_dom_object(cx, Box::new(this), global)
    }
}

impl RTCStatsReportMethods<crate::DomTypeHolder> for RTCStatsReport {
    fn Size(&self) -> u32 {
        self.internal.borrow().len() as u32
    }
}

impl Maplike for RTCStatsReport {
    type Key = DOMString;
    type Value = RTCStats;

    maplike!(self, internal);
}
