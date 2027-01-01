/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://w3c.github.io/webrtc-pc/#rtcstatsreport-object

[Exposed=Window, Pref="dom_webrtc_enabled"]
interface RTCStatsReport {
    readonly maplike<DOMString, RTCStats>;
};

// https://w3c.github.io/webrtc-stats/
// The ones of each type are in dictionaries of their own there.
dictionary RTCStats {
    DOMHighResTimeStamp timestamp;
    DOMString type;
    DOMString id;

    DOMString kind;
    DOMString mid;
    DOMString trackIdentifier;
    DOMString transportId;
    DOMString codecId;
    DOMString localId;
    DOMString remoteId;
    DOMString mediaSourceId;

    unsigned long long packetsSent;
    unsigned long long packetsReceived;
    unsigned long long packetsLost;
    unsigned long long bytesSent;
    unsigned long long bytesReceived;
    unsigned long long nackCount;
    unsigned long long pliCount;
    unsigned long long firCount;
    double jitter;
    double fractionLost;
    double roundTripTime;
    double targetBitrate;
    double audioLevel;
    unsigned long frameWidth;
    unsigned long frameHeight;
    unsigned long framesDecoded;
    unsigned long framesEncoded;
    unsigned long framesReceived;
    unsigned long framesSent;

    DOMString mimeType;
    unsigned long payloadType;
    unsigned long clockRate;
    unsigned long channels;

    DOMString dtlsState;
    DOMString selectedCandidatePairId;
    DOMString localCandidateId;
    DOMString remoteCandidateId;
    DOMString state;
    boolean nominated;
    double currentRoundTripTime;
    double totalRoundTripTime;
    unsigned long long responsesReceived;
    double availableOutgoingBitrate;
    DOMString candidateType;
    DOMString protocol;
};
