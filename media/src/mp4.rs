//! Reads MP4 files, whole ones and those made of fragments.

use crate::demux::{
    Codec, Demuxer, Event, Fields, Header, Input, LONGEST, Packet, SECOND, Step, Stop, Time, Track,
    from_ticks,
};

/// In bytes. The tables of a film with several hours are about a tenth of this.
const LARGEST: u64 = 64 << 20;
/// Of all tracks at a time.
const MOST_SAMPLES: usize = 4_000_000;
const LARGEST_SAMPLE: u32 = 32 << 20;
const MOST_TRACKS: usize = 64;
const MOST_PLACES: usize = 1_000_000;

#[derive(Clone, Copy)]
struct Sample {
    position: u64,
    size: u32,
    /// In ticks of the track.
    decode_time: i64,
    /// How much later it's shown.
    delay: i32,
    duration: u32,
    is_key: bool,
}

/// What fragments leave out.
#[derive(Clone, Copy, Default)]
struct Defaults {
    duration: u32,
    size: u32,
    flags: u32,
}

struct Mp4Track {
    track: Track,
    ticks_per_second: u64,
    /// What to add to all times, in ticks, from the track's list of edits.
    shift: i64,
    /// How long the track waits before it starts.
    wait: Time,
    defaults: Defaults,
    samples: Vec<Sample>,
    next: usize,
    /// Where the next fragment goes on if it doesn't say so.
    end: i64,
}

impl Mp4Track {
    fn time(&self, ticks: i64) -> Time {
        from_ticks(ticks.saturating_add(self.shift), self.ticks_per_second) + self.wait
    }

    fn upcoming(&self) -> Option<&Sample> {
        self.samples.get(self.next)
    }
}

#[derive(Default)]
pub struct Mp4 {
    position: u64,
    tracks: Vec<Mp4Track>,
    is_fragmented: bool,
    /// Where fragments start, and when, in order. Only those where decoding can start, except for
    /// the first one.
    places: Vec<(Time, u64)>,
}

struct Atom {
    kind: [u8; 4],
    /// The start of the content.
    start: u64,
    /// `None` means that it goes on until the file ends.
    end: Option<u64>,
}

impl Mp4 {
    pub fn new() -> Self {
        Self::default()
    }

    fn atom(&self, input: &mut dyn Input) -> Step<Option<Atom>> {
        let start = input.read_some(self.position, 16)?;
        if start.is_empty() {
            return Ok(None);
        }
        if start.len() < 8 {
            input.read(self.position, 8)?;
            return self.atom(input);
        }
        let mut fields = Fields(&start);
        let size = fields.u32()?;
        let kind = fields.u32()?.to_be_bytes();
        let (header, size) = match size {
            0 => (8, None),
            1 => (16, Some(Fields(&input.read(self.position + 8, 8)?).u64()?)),
            size => (8, Some(size.into())),
        };
        if size.is_some_and(|size| size < header) {
            return Err(Stop::Broken("a box is smaller than its header"));
        }
        let end = match size {
            Some(size) => Some(self.position.checked_add(size).ok_or(Stop::TooShort)?),
            None => None,
        };
        Ok(Some(Atom {
            kind,
            start: self.position + header,
            end,
        }))
    }

    fn content(atom: &Atom, input: &mut dyn Input) -> Step<Vec<u8>> {
        let size = atom
            .end
            .map(|end| end - atom.start)
            .filter(|&size| size <= LARGEST);
        input.read(
            atom.start,
            size.ok_or(Stop::Broken("a box is too large"))? as usize,
        )
    }

    fn header(&mut self, content: &[u8]) -> Step<Event> {
        self.tracks.clear();
        self.is_fragmented = false;
        let mut duration = 0;
        // Comes before the tracks.
        let mut movie_ticks_per_second = 0;
        for child in Atoms(content) {
            let (kind, content) = child?;
            match &kind {
                b"mvhd" => {
                    let (is_long, mut fields) = versioned(content)?;
                    fields.take(if is_long { 16 } else { 8 })?;
                    movie_ticks_per_second = fields.u32()?.into();
                    let ticks = fields.u32_or_u64(is_long)?;
                    if ticks != u64::from(u32::MAX) && ticks != u64::MAX {
                        let ticks = i64::try_from(ticks).unwrap_or(i64::MAX);
                        duration = duration.max(from_ticks(ticks, movie_ticks_per_second));
                    }
                }
                b"trak" if self.tracks.len() < MOST_TRACKS => {
                    let most = MOST_SAMPLES - self.count_samples();
                    if let Some(track) = track(content, movie_ticks_per_second, most)? {
                        self.tracks.push(track);
                    }
                }
                b"mvex" => self.is_fragmented = true,
                _ => {}
            }
        }
        // The defaults can come before the tracks.
        for child in Atoms(content) {
            let (b"mvex", content) = as_pair(&child?) else {
                continue;
            };
            for child in Atoms(content) {
                let (b"trex", content) = as_pair(&child?) else {
                    continue;
                };
                let (_, mut fields) = versioned(content)?;
                let id = fields.u32()?;
                fields.u32()?;
                let defaults = Defaults {
                    duration: fields.u32()?,
                    size: fields.u32()?,
                    flags: fields.u32()?,
                };
                if let Some(track) = self.tracks.iter_mut().find(|track| track.track.id == id) {
                    track.defaults = defaults;
                }
            }
        }
        Ok(Event::Header(Header {
            tracks: self
                .tracks
                .iter()
                .map(|track| track.track.clone())
                .collect(),
            duration: (duration > 0).then_some(duration),
        }))
    }

    fn count_samples(&self) -> usize {
        self.tracks.iter().map(|track| track.samples.len()).sum()
    }

    /// The samples that a fragment lists.
    fn fragment(&mut self, start: u64, content: &[u8]) -> Step<()> {
        let mut earliest = LONGEST;
        // Whether the first picture is a key. If there's none, only sound starts anywhere.
        let mut is_key = None;
        for child in Atoms(content) {
            let (b"traf", content) = as_pair(&child?) else {
                continue;
            };
            let mut current = None;
            let mut defaults = Defaults::default();
            let mut base = start;
            // Where the last list of samples ended, and so the next one starts.
            let mut position = start;
            for child in Atoms(content) {
                let (kind, content) = child?;
                match &kind {
                    b"tfhd" => {
                        let mut fields = Fields(content);
                        let flags = fields.u32()? & 0xFF_FFFF;
                        let id = fields.u32()?;
                        let track = self.tracks.iter().position(|track| track.track.id == id);
                        let Some(track) = track else { break };
                        defaults = self.tracks[track].defaults;
                        current = Some(track);
                        if flags & 1 != 0 {
                            base = fields.u64()?;
                            position = base;
                        }
                        if flags & 2 != 0 {
                            fields.u32()?;
                        }
                        if flags & 8 != 0 {
                            defaults.duration = fields.u32()?;
                        }
                        if flags & 0x10 != 0 {
                            defaults.size = fields.u32()?;
                        }
                        if flags & 0x20 != 0 {
                            defaults.flags = fields.u32()?;
                        }
                    }
                    b"tfdt" => {
                        let (is_long, mut fields) = versioned(content)?;
                        let time = fields.u32_or_u64(is_long)?;
                        if let Some(track) = current {
                            self.tracks[track].end = i64::try_from(time).unwrap_or(i64::MAX);
                        }
                    }
                    b"trun" => {
                        let Some(track) = current else { continue };
                        let most = MOST_SAMPLES - self.count_samples();
                        let track = &mut self.tracks[track];
                        earliest = earliest.min(track.time(track.end));
                        let first = track.samples.len();
                        position = run(track, &defaults, base, position, content, most)?;
                        if track.track.codec.is_video() && is_key.is_none() {
                            is_key = track.samples.get(first).map(|sample| sample.is_key);
                        }
                    }
                    _ => {}
                }
            }
        }
        let place = (earliest, start);
        let has_video = self.tracks.iter().any(|track| track.track.codec.is_video());
        if earliest < LONGEST
            && (is_key.unwrap_or(!has_video) || self.places.is_empty())
            && self.places.len() < MOST_PLACES
            && let Err(at) = self.places.binary_search(&place)
        {
            self.places.insert(at, place);
        }
        Ok(())
    }

    /// The list of all fragments, which many files have at the start.
    fn index(&mut self, end: u64, content: &[u8]) -> Step<()> {
        let (is_long, mut fields) = versioned(content)?;
        fields.u32()?;
        let ticks_per_second = u64::from(fields.u32()?);
        let mut ticks = i64::try_from(fields.u32_or_u64(is_long)?).unwrap_or(i64::MAX);
        let mut position = end.saturating_add(fields.u32_or_u64(is_long)?);
        fields.u16()?;
        let mut places = vec![];
        for _ in 0..fields.u16()? {
            let (size, duration, kind) = (fields.u32()?, fields.u32()?, fields.u32()?);
            // Another list instead of fragments.
            if size >> 31 != 0 {
                return Ok(());
            }
            let is_key = kind >> 31 != 0;
            places.push((is_key, (from_ticks(ticks, ticks_per_second), position)));
            position = position.saturating_add(size.into());
            ticks = ticks.saturating_add(duration.into());
        }
        // Some files don't say it for any of them.
        let says_keys = places.iter().any(|(is_key, _)| *is_key);
        places.retain(|(is_key, _)| *is_key || !says_keys);
        self.places
            .extend(places.into_iter().map(|(_, place)| place));
        self.places.sort_unstable();
        self.places.dedup();
        self.places.truncate(MOST_PLACES);
        Ok(())
    }

    /// Which track's sample comes next: the one that is needed first. If they are needed at about
    /// the same time, it's the one that comes first in the file.
    fn upcoming(&self) -> Option<usize> {
        let upcoming = |index: &usize| {
            let track = &self.tracks[*index];
            track
                .upcoming()
                .map(|sample| (track.time(sample.decode_time), sample.position))
        };
        (0..self.tracks.len())
            .filter(|index| upcoming(index).is_some())
            .reduce(|best, index| {
                let (Some(first), Some(second)) = (upcoming(&best), upcoming(&index)) else {
                    return best;
                };
                let is_better = if first.0.abs_diff(second.0) < SECOND as u64 {
                    second.1 < first.1
                } else {
                    second.0 < first.0
                };
                if is_better { index } else { best }
            })
    }

    /// Nothing before this is needed any more, except to seek.
    pub fn position(&self) -> u64 {
        let samples = self.tracks.iter().filter_map(Mp4Track::upcoming);
        samples
            .map(|sample| sample.position)
            .fold(self.position, u64::min)
    }

    /// Whether samples of a fragment are still missing.
    pub fn is_in_segment(&self) -> bool {
        self.upcoming().is_some()
    }

    pub fn is_fragmented(&self) -> bool {
        self.is_fragmented
    }

    /// Another header or fragment follows here.
    pub fn restart(&mut self, position: u64) {
        self.position = position;
        self.forget_samples();
    }

    fn forget_samples(&mut self) {
        for track in &mut self.tracks {
            track.samples.clear();
            track.next = 0;
        }
    }
}

impl Demuxer for Mp4 {
    fn next(&mut self, input: &mut dyn Input) -> Step<Event> {
        if let Some(index) = self.upcoming() {
            let track = &mut self.tracks[index];
            let sample = track.samples[track.next];
            let data = input.read(sample.position, sample.size as usize)?;
            track.next += 1;
            let packet = Packet {
                track: track.track.id,
                time: track.time(sample.decode_time.saturating_add(sample.delay.into())),
                decode_time: track.time(sample.decode_time),
                duration: Some(from_ticks(sample.duration.into(), track.ticks_per_second)),
                is_key: sample.is_key || !track.track.codec.is_video(),
                data,
                setup: None,
            };
            if self.is_fragmented && track.next == track.samples.len() {
                track.samples.clear();
                track.next = 0;
            }
            return Ok(Event::Packet(packet));
        }
        let Some(atom) = self.atom(input)? else {
            return Ok(Event::End);
        };
        let mut event = Event::Nothing;
        match &atom.kind {
            b"moov" => event = self.header(&Self::content(&atom, input)?)?,
            b"moof" => {
                let content = Self::content(&atom, input)?;
                self.fragment(self.position, &content)?;
                event = Event::Segment;
            }
            b"sidx" => {
                let content = Self::content(&atom, input)?;
                self.index(atom.end.unwrap_or(atom.start), &content)?;
            }
            _ => {}
        }
        match atom.end {
            Some(end) => self.position = end,
            None => return Ok(Event::End),
        }
        Ok(event)
    }

    fn seek(&mut self, time: Time, _: &mut dyn Input) -> Step<()> {
        if self.is_fragmented {
            self.forget_samples();
            let place = self.places.partition_point(|(place, _)| *place <= time);
            if let Some((_, position)) = self.places.get(place.saturating_sub(1)) {
                self.position = *position;
            }
            return Ok(());
        }
        // Pictures decide where decoding starts, and sound starts at the same time.
        let mut start = time;
        for is_video in [true, false] {
            for track in &mut self.tracks {
                if track.track.codec.is_video() != is_video {
                    continue;
                }
                let is_before = |sample: &Sample| track.time(sample.decode_time) <= start;
                let end = track.samples.partition_point(is_before);
                track.next = (0..end)
                    .rev()
                    .find(|&at| track.samples[at].is_key)
                    .unwrap_or(0);
                if is_video && let Some(sample) = track.samples.get(track.next) {
                    start = start.min(track.time(sample.decode_time));
                }
            }
        }
        Ok(())
    }
}

/// Reads one list of samples of a fragment, but not more than `most`. Returns where the data of the
/// last one ends.
fn run(
    track: &mut Mp4Track,
    defaults: &Defaults,
    base: u64,
    mut position: u64,
    content: &[u8],
    most: usize,
) -> Step<u64> {
    let mut fields = Fields(content);
    let flags = fields.u32()? & 0xFF_FFFF;
    let count = fields.u32()? as usize;
    if flags & 1 != 0 {
        let offset = fields.u32()?.cast_signed();
        position = base
            .checked_add_signed(offset.into())
            .ok_or(Stop::Broken("a bad position"))?;
    }
    let first_flags = if flags & 4 != 0 {
        Some(fields.u32()?)
    } else {
        None
    };
    if count > most {
        return Err(Stop::Broken("too many samples"));
    }
    for index in 0..count {
        let mut field = |flag, default| {
            if flags & flag != 0 {
                fields.u32()
            } else {
                Ok(default)
            }
        };
        let duration = field(0x100, defaults.duration)?;
        let size = field(0x200, defaults.size)?;
        let sample_flags = field(0x400, defaults.flags)?;
        let delay = field(0x800, 0)?.cast_signed();
        let sample_flags = first_flags.filter(|_| index == 0).unwrap_or(sample_flags);
        if size > LARGEST_SAMPLE {
            return Err(Stop::Broken("a sample is too large"));
        }
        track.samples.push(Sample {
            position,
            size,
            decode_time: track.end,
            delay,
            duration,
            is_key: sample_flags & 0x1_0000 == 0,
        });
        position = position
            .checked_add(size.into())
            .ok_or(Stop::Broken("a bad position"))?;
        track.end = track.end.saturating_add(duration.into());
    }
    Ok(position)
}

/// Everything about a track. `None` if it's of a kind that isn't known here.
fn track(content: &[u8], movie_ticks_per_second: u64, most: usize) -> Step<Option<Mp4Track>> {
    let (mut id, mut ticks_per_second, mut table) = (0, 0, None);
    let mut edits = None;
    let mut handler = [0; 4];
    for child in Atoms(content) {
        let (kind, content) = child?;
        match &kind {
            b"tkhd" => {
                let (is_long, mut fields) = versioned(content)?;
                fields.take(if is_long { 16 } else { 8 })?;
                id = fields.u32()?;
            }
            b"edts" => edits = find(content, b"elst")?,
            b"mdia" => {
                if let Some(content) = find(content, b"mdhd")? {
                    let (is_long, mut fields) = versioned(content)?;
                    fields.take(if is_long { 16 } else { 8 })?;
                    ticks_per_second = u64::from(fields.u32()?);
                }
                if let Some(content) = find(content, b"hdlr")? {
                    let mut fields = Fields(content);
                    fields.take(8)?;
                    handler = fields.u32()?.to_be_bytes();
                }
                table = match find(content, b"minf")? {
                    Some(content) => find(content, b"stbl")?,
                    None => None,
                };
            }
            _ => {}
        }
    }
    let Some(table) = table else { return Ok(None) };
    if ticks_per_second == 0 || !matches!(&handler, b"vide" | b"soun") {
        return Ok(None);
    }
    let Some(description) = find(table, b"stsd")? else {
        return Ok(None);
    };
    let Some(track) = describe(id, &handler == b"vide", description)? else {
        return Ok(None);
    };
    let samples = samples(table, most)?;
    let (shift, wait) = edits.map_or(Ok((0, 0)), shift)?;
    Ok(Some(Mp4Track {
        shift,
        wait: from_ticks(wait, movie_ticks_per_second),
        track,
        ticks_per_second,
        defaults: Defaults::default(),
        samples,
        next: 0,
        end: 0,
    }))
}

/// Most files only use edits to say which picture is the first one, and how long a track waits
/// before it starts: the first in the ticks of the track, the second in those of the file.
fn shift(content: &[u8]) -> Step<(i64, i64)> {
    let (is_long, mut fields) = versioned(content)?;
    let mut wait = 0_i64;
    for _ in 0..fields.u32()? {
        let length = fields.u32_or_u64(is_long)?;
        let start = if is_long {
            fields.u64()?.cast_signed()
        } else {
            fields.u32()?.cast_signed().into()
        };
        fields.u32()?;
        if start >= 0 {
            return Ok((start.saturating_neg(), wait));
        }
        wait = wait.saturating_add_unsigned(length);
    }
    Ok((0, wait))
}

fn describe(id: u32, is_video: bool, content: &[u8]) -> Step<Option<Track>> {
    let Some(entry) = Atoms(content.get(8..).unwrap_or(&[])).next() else {
        return Ok(None);
    };
    let (kind, content) = entry?;
    let mut fields = Fields(content);
    fields.take(8)?;
    let mut track = Track {
        id,
        codec: Codec::Other,
        setup: vec![],
        width: 0,
        height: 0,
        rate: 0,
        channels: 0,
    };
    if is_video {
        fields.take(16)?;
        track.width = fields.u16()?.into();
        track.height = fields.u16()?.into();
        fields.take(50)?;
    } else {
        let version = fields.u16()?;
        fields.take(6)?;
        track.channels = fields.u16()?.into();
        fields.take(6)?;
        track.rate = fields.u32()? >> 16;
        // From QuickTime.
        if version == 1 {
            fields.take(16)?;
        }
    }
    let setup = |kind| Ok(find(fields.0, kind)?.map(<[u8]>::to_vec));
    let (codec, setup) = match &kind {
        b"avc1" | b"avc3" => (Codec::H264, setup(b"avcC")?),
        b"vp08" => (Codec::Vp8, Some(vec![])),
        b"vp09" => (Codec::Vp9, Some(vec![])),
        b"av01" => (Codec::Av1, setup(b"av1C")?),
        b"Opus" => (
            Codec::Opus,
            setup(b"dOps")?.and_then(|setup| opus_head(&setup)),
        ),
        b"fLaC" => (
            Codec::Flac,
            setup(b"dfLa")?.and_then(|setup| Some(setup.get(8..42)?.to_vec())),
        ),
        b".mp3" => (Codec::Mp3, Some(vec![])),
        b"mp4a" => match find(fields.0, b"esds")? {
            Some(content) => match elementary_stream(content.get(4..).unwrap_or(&[]))? {
                Some((codec, setup)) => (codec, Some(setup)),
                None => return Ok(None),
            },
            None => return Ok(None),
        },
        _ => return Ok(None),
    };
    let Some(setup) = setup else { return Ok(None) };
    track.codec = codec;
    track.setup = setup;
    Ok(Some(track))
}

/// The same data as in WebM and Ogg files.
fn opus_head(setup: &[u8]) -> Option<Vec<u8>> {
    let &[
        _,
        channels,
        skip_high,
        skip_low,
        a,
        b,
        c,
        d,
        gain_high,
        gain_low,
        ref mapping @ ..,
    ] = setup
    else {
        return None;
    };
    let mut head = b"OpusHead\x01".to_vec();
    head.extend([
        channels, skip_low, skip_high, d, c, b, a, gain_low, gain_high,
    ]);
    head.extend(mapping);
    Some(head)
}

/// Finds the codec and its setup inside of MPEG-4's own lists.
fn elementary_stream(mut content: &[u8]) -> Step<Option<(Codec, Vec<u8>)>> {
    let mut codec = None;
    while !content.is_empty() {
        let mut fields = Fields(content);
        let tag = fields.u8()?;
        let mut length = 0;
        for _ in 0..4 {
            let byte = fields.u8()?;
            length = (length << 7) | usize::from(byte & 0x7F);
            if byte & 0x80 == 0 {
                break;
            }
        }
        match tag {
            // The stream. What follows is inside of it.
            3 => {
                fields.u16()?;
                let flags = fields.u8()?;
                if flags & 0x80 != 0 {
                    fields.u16()?;
                }
                if flags & 0x40 != 0 {
                    let length = fields.u8()?;
                    fields.take(length.into())?;
                }
                if flags & 0x20 != 0 {
                    fields.u16()?;
                }
            }
            4 => {
                codec = match fields.u8()? {
                    0x40 | 0x66..=0x68 => Some(Codec::Aac),
                    0x69 | 0x6B => Some(Codec::Mp3),
                    _ => return Ok(None),
                };
                fields.take(12)?;
            }
            5 => {
                let setup = fields.take(length)?.to_vec();
                return Ok(codec.map(|codec| (codec, setup)));
            }
            _ => {
                fields.take(length)?;
            }
        }
        content = fields.0;
    }
    Ok(codec
        .filter(|codec| *codec == Codec::Mp3)
        .map(|codec| (codec, vec![])))
}

/// The samples of a file without fragments, which may not be more than `most`.
fn samples(table: &[u8], most: usize) -> Step<Vec<Sample>> {
    let entries = |kind| -> Step<Option<(u32, Fields<'_>)>> {
        let Some(content) = find(table, kind)? else {
            return Ok(None);
        };
        let (_, mut fields) = versioned(content)?;
        Ok(Some((fields.u32()?, fields)))
    };

    let mut sizes = vec![];
    if let Some((same_size, mut fields)) = entries(b"stsz")? {
        let count = fields.u32()? as usize;
        if count > most {
            return Err(Stop::Broken("too many samples"));
        }
        for _ in 0..count {
            let size = if same_size > 0 {
                same_size
            } else {
                fields.u32()?
            };
            if size > LARGEST_SAMPLE {
                return Err(Stop::Broken("a sample is too large"));
            }
            sizes.push(size);
        }
    }
    let mut samples = Vec::with_capacity(sizes.len());

    // Where the samples are: chunk by chunk.
    let mut chunks: Vec<u64> = vec![];
    if let Some((count, mut fields)) = entries(b"stco")? {
        for _ in 0..count {
            chunks.push(fields.u32()?.into());
        }
    } else if let Some((count, mut fields)) = entries(b"co64")? {
        for _ in 0..count {
            chunks.push(fields.u64()?);
        }
    }
    let mut groups = vec![];
    if let Some((count, mut fields)) = entries(b"stsc")? {
        for _ in 0..count {
            let (first, per_chunk) = (fields.u32()?, fields.u32()?);
            fields.u32()?;
            groups.push((first as usize, per_chunk));
        }
    }
    let mut sizes = sizes.into_iter();
    let mut group = 0;
    'chunks: for (index, &start) in chunks.iter().enumerate() {
        while groups
            .get(group + 1)
            .is_some_and(|(first, _)| *first <= index + 1)
        {
            group += 1;
        }
        let mut position = start;
        for _ in 0..groups.get(group).map_or(0, |(_, per_chunk)| *per_chunk) {
            let Some(size) = sizes.next() else {
                break 'chunks;
            };
            samples.push(Sample {
                position,
                size,
                decode_time: 0,
                delay: 0,
                duration: 0,
                is_key: true,
            });
            position = position.saturating_add(size.into());
        }
    }

    let mut time = 0_i64;
    let mut rest = samples.iter_mut();
    if let Some((count, mut fields)) = entries(b"stts")? {
        for _ in 0..count {
            let (same, duration) = (fields.u32()?, fields.u32()?);
            for sample in rest.by_ref().take(same as usize) {
                sample.decode_time = time;
                sample.duration = duration;
                time = time.saturating_add(duration.into());
            }
        }
    }
    rest.for_each(|sample| sample.decode_time = time);
    let mut rest = samples.iter_mut();
    if let Some((count, mut fields)) = entries(b"ctts")? {
        for _ in 0..count {
            let (same, delay) = (fields.u32()?, fields.u32()?.cast_signed());
            rest.by_ref()
                .take(same as usize)
                .for_each(|sample| sample.delay = delay);
        }
    }
    if let Some((count, mut fields)) = entries(b"stss")? {
        samples.iter_mut().for_each(|sample| sample.is_key = false);
        for _ in 0..count {
            let number = fields.u32()? as usize;
            if let Some(sample) = number.checked_sub(1).and_then(|at| samples.get_mut(at)) {
                sample.is_key = true;
            }
        }
    }
    Ok(samples)
}

/// The boxes inside of one that was read as a whole.
struct Atoms<'a>(&'a [u8]);

impl<'a> Iterator for Atoms<'a> {
    type Item = Step<([u8; 4], &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        // Some files end a list with four zeros.
        if self.0.len() < 8 {
            return None;
        }
        let mut child = || {
            let mut fields = Fields(self.0);
            let size = fields.u32()?;
            let kind = fields.u32()?.to_be_bytes();
            let size = match size {
                0 => fields.0.len() as u64,
                1 => fields.u64()?.checked_sub(16).ok_or(TOO_SMALL)?,
                size => u64::from(size).checked_sub(8).ok_or(TOO_SMALL)?,
            };
            let content = fields.take(usize::try_from(size).unwrap_or(usize::MAX))?;
            self.0 = fields.0;
            Ok((kind, content))
        };
        let child = child();
        if child.is_err() {
            self.0 = &[];
        }
        Some(child)
    }
}

const TOO_SMALL: Stop = Stop::Broken("a box is smaller than its header");

fn as_pair<'a, 'b>(atom: &'b ([u8; 4], &'a [u8])) -> (&'b [u8; 4], &'a [u8]) {
    (&atom.0, atom.1)
}

fn find<'a>(content: &'a [u8], wanted: &[u8; 4]) -> Step<Option<&'a [u8]>> {
    for child in Atoms(content) {
        let (kind, content) = child?;
        if kind == *wanted {
            return Ok(Some(content));
        }
    }
    Ok(None)
}

/// Splits off the version and flags. The newer version has longer times.
fn versioned(content: &[u8]) -> Step<(bool, Fields<'_>)> {
    let mut fields = Fields(content);
    let version = fields.u32()? >> 24;
    Ok((version == 1, fields))
}
