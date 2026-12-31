//! Reads sound without a file format around it: MP3 that a page adds, and AAC with ADTS headers.
//! Each packet has a header of its own, and none says when it's played.

use crate::demux::{
    Codec, Demuxer, Event, Header, Input, Packet, Step, Stop, Time, Track, from_ticks,
};

pub struct Bare {
    is_mp3: bool,
    position: u64,
    /// As of the last packet.
    track: Option<Track>,
    /// The packets follow each other.
    time: Time,
}

impl Bare {
    pub fn new(is_mp3: bool) -> Self {
        Self {
            is_mp3,
            position: 0,
            track: None,
            time: 0,
        }
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    /// Another packet follows here.
    pub fn restart(&mut self, position: u64) {
        self.position = position;
    }

    /// The header of the next packet, or `None` after something else was passed.
    fn header(&mut self, input: &mut dyn Input) -> Step<Option<(Track, u64, usize, i64)>> {
        // Notes about the title and such, before or after the sound.
        let skipped = match &input.read(self.position, 3)?[..] {
            b"ID3" => {
                let size = input.read(self.position + 6, 4)?;
                10 + size
                    .iter()
                    .fold(0, |size, byte| size << 7 | u64::from(byte & 0x7F))
            }
            b"TAG" => 128,
            _ => {
                let header = input.read(self.position, 7)?;
                let packet = if self.is_mp3 {
                    mp3(&header)
                } else {
                    adts(&header)
                };
                return packet
                    .ok_or(Stop::Broken("this isn't the start of a packet"))
                    .map(Some);
            }
        };
        self.position += skipped;
        Ok(None)
    }

    fn pass(&mut self, size: u64, samples: i64, rate: u32) -> Time {
        self.position += size;
        let duration = from_ticks(samples, rate.into());
        self.time += duration;
        duration
    }
}

impl Demuxer for Bare {
    fn next(&mut self, input: &mut dyn Input) -> Step<Event> {
        let Some((track, header_size, size, samples)) = self.header(input)? else {
            return Ok(Event::Nothing);
        };
        if self.track.as_ref() != Some(&track) {
            self.track = Some(track.clone());
            return Ok(Event::Header(Header {
                tracks: vec![track],
                duration: None,
            }));
        }
        let data = input.read(self.position + header_size, size)?;
        let time = self.time;
        let duration = self.pass(header_size + size as u64, samples, track.rate);
        Ok(Event::Packet(Packet {
            track: track.id,
            time,
            decode_time: time,
            duration: Some(duration),
            is_key: true,
            data,
            setup: None,
        }))
    }

    /// Nothing says where a time is, so this looks at each packet on the way.
    fn seek(&mut self, time: Time, input: &mut dyn Input) -> Step<()> {
        if time < self.time {
            (self.position, self.time) = (0, 0);
        }
        while self.time < time {
            if let Some((track, header_size, size, samples)) = self.header(input)? {
                self.pass(header_size + size as u64, samples, track.rate);
            }
        }
        Ok(())
    }
}

fn track(codec: Codec, setup: Vec<u8>, rate: u32, channels: u32) -> Track {
    Track {
        id: 1,
        codec,
        setup,
        width: 0,
        height: 0,
        rate,
        channels,
    }
}

/// The track, the sizes of the header and of the rest, and how many samples there are. The decoder
/// needs the header too, so that is part of the rest here.
fn mp3(header: &[u8]) -> Option<(Track, u64, usize, i64)> {
    const RATES: [u32; 3] = [44_100, 48_000, 32_000];
    let &[0xFF, second, third, fourth, ..] = header else {
        return None;
    };
    // The third layer, which is what "MP3" means.
    if second & 0xE6 != 0xE2 {
        return None;
    }
    let (divisor, samples) = match second >> 3 & 3 {
        3 => (1, 1152),
        2 => (2, 576),
        0 => (4, 576),
        _ => return None,
    };
    let kilobits: [u32; 14] = if divisor == 1 {
        [
            32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ]
    } else {
        [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
    };
    let kilobits = kilobits.get(usize::from(third >> 4).checked_sub(1)?)?;
    let rate = RATES.get(usize::from(third >> 2 & 3))? / divisor;
    let size = samples / 8 * kilobits * 1000 / rate + u32::from(third >> 1 & 1);
    let channels = if fourth >> 6 == 3 { 1 } else { 2 };
    Some((
        track(Codec::Mp3, vec![], rate, channels),
        0,
        size as usize,
        samples.into(),
    ))
}

/// The same for AAC, whose decoder gets what the header says as its setup.
fn adts(header: &[u8]) -> Option<(Track, u64, usize, i64)> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8000, 7350,
    ];
    let &[0xFF, second, third, fourth, fifth, sixth, seventh] = header else {
        return None;
    };
    // Several blocks in one packet are allowed, but nobody uses that.
    if second & 0xF6 != 0xF0 || seventh & 3 != 0 {
        return None;
    }
    let rate_index = third >> 2 & 15;
    let rate = *RATES.get(usize::from(rate_index))?;
    let channels = (third & 1) << 2 | fourth >> 6;
    let profile = (third >> 6) + 1;
    let setup = vec![
        profile << 3 | rate_index >> 1,
        rate_index << 7 | channels << 3,
    ];
    let size = usize::from(fourth & 3) << 11 | usize::from(fifth) << 3 | usize::from(sixth >> 5);
    let header_size = if second & 1 == 1 { 7 } else { 9 };
    let rest = size.checked_sub(header_size).filter(|&rest| rest > 0)?;
    Some((
        track(Codec::Aac, setup, rate, channels.into()),
        header_size as u64,
        rest,
        1024,
    ))
}
