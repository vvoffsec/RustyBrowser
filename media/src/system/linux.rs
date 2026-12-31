//! H.264 with OpenH264. Cisco pays the patent license for the library, but only for the file that
//! Cisco built and that this computer has got from there. See [`crate::openh264`]. AAC needs nothing
//! from the system here, see [`crate::sound`].

use std::ffi::{OsStr, c_char, c_int, c_long, c_uchar, c_uint, c_void};
use std::mem::offset_of;
use std::ptr::{self, NonNull, null_mut};
use std::slice;
use std::sync::OnceLock;

use libloading::Library;

use super::{Colors, Frame, Pictures, Sound};
use crate::demux::{Fields, Step, Stop, Time, Track};
use crate::pictures::{Bits, Broken};

// What follows is from wels/codec_api.h, codec_app_def.h and codec_def.h of OpenH264 2.7.0.

/// `SDecodingParam`
#[repr(C)]
struct Settings {
    file_name: *mut c_char,
    cpu_load: c_uint,
    layer: c_uchar,
    concealment: c_int,
    only_parses: bool,
    size_of_kind: c_uint,
    kind: c_int,
}

/// `SBufferInfo`
#[repr(C)]
struct Output {
    has_picture: c_int,
    time_in: u64,
    time_out: u64,
    width: c_int,
    height: c_int,
    format: c_int,
    /// Of the brightness, and of both planes for color.
    strides: [c_int; 2],
    planes: [*const u8; 3],
}

const _: () = {
    assert!(size_of::<Settings>() == 32 && offset_of!(Settings, layer) == 12);
    assert!(offset_of!(Settings, concealment) == 16 && offset_of!(Settings, only_parses) == 20);
    assert!(offset_of!(Settings, size_of_kind) == 24 && offset_of!(Settings, kind) == 28);
    assert!(size_of::<Output>() == 72 && offset_of!(Output, time_out) == 16);
    assert!(offset_of!(Output, width) == 24 && offset_of!(Output, strides) == 36);
    assert!(offset_of!(Output, planes) == 48);
};

/// `ISVCDecoder`, which starts with a pointer to its functions.
type Object = *const Functions;

/// `ISVCDecoderVtbl`. The functions that aren't used here are only pointers.
#[repr(C)]
struct Functions {
    initialize: unsafe extern "C" fn(*mut Object, *const Settings) -> c_long,
    uninitialize: unsafe extern "C" fn(*mut Object) -> c_long,
    decode_frame: *const c_void,
    decode_frame_no_delay: *const c_void,
    decode_frame_2: unsafe extern "C" fn(
        *mut Object,
        *const u8,
        c_int,
        *mut [*mut u8; 3],
        *mut Output,
    ) -> c_int,
    flush_frame: unsafe extern "C" fn(*mut Object, *mut [*mut u8; 3], *mut Output) -> c_int,
    decode_parser: *const c_void,
    decode_frame_ex: *const c_void,
    set_option: unsafe extern "C" fn(*mut Object, c_int, *mut c_void) -> c_long,
    get_option: *const c_void,
}

/// `DECODER_OPTION_TRACE_LEVEL`
const LOG_LEVEL: c_int = 9;
/// `ERROR_CON_SLICE_COPY`: what is missing is copied from the picture before.
const COPY_WHAT_IS_MISSING: c_int = 2;
/// `VIDEO_BITSTREAM_AVC`
const NORMAL_VIDEO: c_int = 0;
/// `dsOutOfMemory` and `dsRefListNullPtrs`. The decoder has forgotten everything then.
const HAS_RESTARTED: c_int = 0x4000 | 0x40;
/// The most pictures that the decoder keeps until it's their turn.
const MOST_WAITING: usize = 16;

struct OpenH264 {
    create: unsafe extern "C" fn(*mut *mut Object) -> c_long,
    destroy: unsafe extern "C" fn(*mut Object),
    /// The functions above are only there while this is.
    _library: Library,
}

static OPENH264: OnceLock<OpenH264> = OnceLock::new();

impl OpenH264 {
    /// # Safety
    ///
    /// It has to be a build of OpenH264 whose functions match the ones above.
    unsafe fn load(path: impl AsRef<OsStr>) -> Result<Self, libloading::Error> {
        // SAFETY: the caller vouches for the library, and the types are those of its header.
        unsafe {
            let library = Library::new(path.as_ref())?;
            Ok(Self {
                create: *library.get(b"WelsCreateDecoder\0")?,
                destroy: *library.get(b"WelsDestroyDecoder\0")?,
                _library: library,
            })
        }
    }
}

/// The browser process gives the library as the standard input. Without one that's empty, and there
/// is no H.264.
pub fn prepare() {
    // SAFETY: the browser process has compared the file with the hash of Cisco's version 2.7.0, and
    // nobody can change it after that.
    if let Ok(library) = unsafe { OpenH264::load("/proc/self/fd/0") } {
        let _ = OPENH264.set(library);
    }
}

pub fn pictures(track: &Track) -> Option<Box<dyn Pictures>> {
    Some(Box::new(H264::new(OPENH264.get()?, &track.setup)?))
}

pub fn sound(_: &Track) -> Option<Box<dyn Sound>> {
    None
}

/// Each unit of a video starts with this, instead of its length as in an MP4 file.
const START: [u8; 4] = [0, 0, 0, 1];

struct H264 {
    library: &'static OpenH264,
    decoder: NonNull<Object>,
    /// The units that describe the video, which come before the first picture.
    setup: Vec<u8>,
    /// How many bytes the length of a unit takes in a packet.
    length_size: usize,
    looks: Looks,
    /// The time of the first picture after the start or a reset, until a later one follows.
    first: Option<Time>,
}

impl H264 {
    fn new(library: &'static OpenH264, setup: &[u8]) -> Option<Self> {
        let mut looks = UNKNOWN;
        let (setup, length_size) = read_setup(setup, &mut looks).ok()?;
        let decoder = open(library)?;
        let mut this = Self {
            library,
            decoder,
            setup,
            length_size,
            looks,
            first: None,
        };
        // This fails for the kinds of H.264 that the library can't decode.
        this.send_setup().then_some(this)
    }

    /// Videos can also have these units in their packets instead.
    fn send_setup(&mut self) -> bool {
        let setup = std::mem::take(&mut self.setup);
        let works = setup.is_empty() || self.send(&setup, 0, &mut vec![]) == 0;
        self.setup = setup;
        works
    }

    /// Gives units to the decoder, or tells it with none that the picture is complete. Returns the
    /// decoder's error, or zero.
    fn send(&mut self, units: &[u8], time: Time, frames: &mut Vec<Frame>) -> c_int {
        let Ok(length) = c_int::try_from(units.len()) else {
            return HAS_RESTARTED;
        };
        let start = if units.is_empty() {
            ptr::null()
        } else {
            units.as_ptr()
        };
        self.take(time, frames, |decoder, functions, planes, output| {
            // SAFETY: the decoder is open, reads `length` bytes, and writes only to the last two.
            unsafe { (functions.decode_frame_2)(decoder, start, length, planes, output) }
        })
    }

    /// Calls a function that can give out a picture, and copies that.
    fn take(
        &mut self,
        time: Time,
        frames: &mut Vec<Frame>,
        call: impl FnOnce(*mut Object, &Functions, &mut [*mut u8; 3], &mut Output) -> c_int,
    ) -> c_int {
        let mut planes = [null_mut(); 3];
        let mut output = Output {
            has_picture: 0,
            time_in: time as u64,
            time_out: 0,
            width: 0,
            height: 0,
            format: 0,
            strides: [0; 2],
            planes: [ptr::null(); 3],
        };
        // SAFETY: the decoder is open, so it points to its functions.
        let functions = unsafe { &**self.decoder.as_ptr() };
        let error = call(self.decoder.as_ptr(), functions, &mut planes, &mut output);
        if output.has_picture == 1 {
            // SAFETY: the decoder has just filled this in, and wasn't called again.
            frames.extend(unsafe { copy(&output, &self.looks) });
        }
        error
    }
}

fn open(library: &OpenH264) -> Option<NonNull<Object>> {
    let settings = Settings {
        file_name: null_mut(),
        cpu_load: 0,
        layer: c_uchar::MAX,
        concealment: COPY_WHAT_IS_MISSING,
        only_parses: false,
        size_of_kind: size_of::<[c_uint; 2]>() as c_uint,
        kind: NORMAL_VIDEO,
    };
    let mut decoder = null_mut();
    // SAFETY: all pointers are valid for these calls, and a decoder that was made has its functions.
    unsafe {
        if (library.create)(&mut decoder) != 0 {
            return None;
        }
        let decoder = NonNull::new(decoder)?;
        let functions = &**decoder.as_ptr();
        // It would write text about broken videos to the standard error.
        let mut quiet: c_int = 0;
        (functions.set_option)(decoder.as_ptr(), LOG_LEVEL, (&raw mut quiet).cast());
        if (functions.initialize)(decoder.as_ptr(), &settings) != 0 {
            (library.destroy)(decoder.as_ptr());
            return None;
        }
        Some(decoder)
    }
}

fn close(library: &OpenH264, decoder: NonNull<Object>) {
    // SAFETY: `open` made it, and the callers don't use it again.
    unsafe {
        ((**decoder.as_ptr()).uninitialize)(decoder.as_ptr());
        (library.destroy)(decoder.as_ptr());
    }
}

/// # Safety
///
/// The planes have to be as large as the rest says.
unsafe fn copy(output: &Output, looks: &Looks) -> Option<Frame> {
    let (width, height) = (
        usize::try_from(output.width).ok()?,
        usize::try_from(output.height).ok()?,
    );
    let (half_width, half_height) = (width.div_ceil(2), height.div_ceil(2));
    let [stride, color_stride] = output
        .strides
        .map(|stride| usize::try_from(stride).unwrap_or(0));
    if width == 0 || height == 0 || stride < width || color_stride < half_width {
        return None;
    }
    let mut planes = Vec::with_capacity(width * height + 2 * half_width * half_height);
    let [y, u, v] = output.planes;
    for (start, stride, width, height) in [
        (y, stride, width, height),
        (u, color_stride, half_width, half_height),
        (v, color_stride, half_width, half_height),
    ] {
        if start.is_null() {
            return None;
        }
        for row in 0..height {
            // SAFETY: the plane has this many rows of this width, `stride` bytes apart.
            planes.extend_from_slice(unsafe {
                slice::from_raw_parts(start.add(row * stride), width)
            });
        }
    }
    Some(Frame {
        time: output.time_out as Time,
        width: width as u32,
        height: height as u32,
        planes,
        colors: looks.colors,
        is_full_range: looks.is_full_range,
    })
}

impl Pictures for H264 {
    fn decode(&mut self, data: &[u8], time: Time) -> Result<Vec<Frame>, Broken> {
        let units = with_starts(data, self.length_size, &mut self.looks).map_err(|_| Broken)?;
        if units.is_empty() {
            return Ok(vec![]);
        }
        // Right after the first picture, some videos have pictures that are shown before it. They need
        // others that were never decoded, and the library would forget the first one because of that.
        let first = *self.first.get_or_insert(time);
        if time < first {
            return Ok(vec![]);
        }
        if time > first {
            self.first = Some(Time::MIN);
        }
        let mut frames = vec![];
        // The second call has it decode the picture now, instead of when the next one starts.
        let error = self.send(&units, time, &mut frames) | self.send(&[], time, &mut frames);
        if error & HAS_RESTARTED != 0 {
            self.reset();
        }
        // What is missing in a picture was replaced as well as possible.
        if error != 0 && frames.is_empty() {
            Err(Broken)
        } else {
            Ok(frames)
        }
    }

    fn finish(&mut self) -> Vec<Frame> {
        let mut frames = vec![];
        for _ in 0..MOST_WAITING {
            self.take(0, &mut frames, |decoder, functions, planes, output| {
                // SAFETY: the decoder is open, and writes only to the last two.
                unsafe { (functions.flush_frame)(decoder, planes, output) }
            });
        }
        frames
    }

    fn reset(&mut self) {
        // The library has no function for this. If there's no memory for a new decoder, the old one
        // goes on, and shows a few wrong pictures.
        if let Some(decoder) = open(self.library) {
            close(self.library, std::mem::replace(&mut self.decoder, decoder));
            self.send_setup();
        }
        self.first = None;
    }
}

impl Drop for H264 {
    fn drop(&mut self) {
        close(self.library, self.decoder);
    }
}

/// Reads `avcC`: the units that describe the video, and how many bytes the lengths in packets take.
fn read_setup(setup: &[u8], looks: &mut Looks) -> Step<(Vec<u8>, usize)> {
    let mut fields = Fields(setup);
    fields.take(4)?;
    let length_size = usize::from(fields.u8()? & 3) + 1;
    let mut units = vec![];
    // First those for the whole video, then those for pictures. Only five bits count for the first.
    for mask in [0x1f, 0xff] {
        for _ in 0..fields.u8()? & mask {
            let length = fields.u16()?;
            add_unit(&mut units, fields.take(length.into())?, looks);
        }
    }
    Ok((units, length_size))
}

/// Replaces the length in front of each unit.
fn with_starts(data: &[u8], length_size: usize, looks: &mut Looks) -> Step<Vec<u8>> {
    let mut fields = Fields(data);
    let mut units = Vec::with_capacity(data.len() + 64);
    while !fields.is_empty() {
        let length = fields
            .take(length_size)?
            .iter()
            .try_fold(0_usize, |length, &byte| {
                length.checked_mul(256)?.checked_add(byte.into())
            });
        let unit = fields.take(length.ok_or(Stop::Broken("a unit is too long"))?)?;
        add_unit(&mut units, unit, looks);
    }
    Ok(units)
}

fn add_unit(units: &mut Vec<u8>, unit: &[u8], looks: &mut Looks) {
    const DESCRIBES_VIDEO: u8 = 7;
    let Some(kind) = unit.first().map(|byte| byte & 0x1f) else {
        return;
    };
    units.extend(START);
    if kind != DESCRIBES_VIDEO {
        units.extend(unit);
        return;
    }
    // After two zeros there's a 3 where the next byte could make them look like a start.
    let mut zeros = 0;
    let mut unit = unit.to_vec();
    unit.retain(|&byte| {
        let is_filler = zeros >= 2 && byte == 3;
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        !is_filler
    });
    if let Some(found) = change_description(&mut unit) {
        *looks = found;
    }
    zeros = 0;
    for byte in unit {
        if zeros >= 2 && byte <= 3 {
            units.push(3);
            zeros = 0;
        }
        units.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
}

/// What a video says about its colors, which the library doesn't tell.
#[derive(Clone, Copy)]
struct Looks {
    colors: Colors,
    is_full_range: bool,
}

const UNKNOWN: Looks = Looks {
    colors: Colors::Unknown,
    is_full_range: false,
};

/// Reads a sequence parameter set, the unit that describes the whole video, and allows gaps between
/// the numbers of its pictures. There are some after a jump to a place that needs no pictures from
/// before but doesn't forget them either. The library would never trust a picture again then.
fn change_description(unit: &mut [u8]) -> Option<Looks> {
    let mut bits = Bits {
        data: unit,
        position: 8,
    };
    let profile = bits.read(8)?;
    bits.read(16)?;
    number(&mut bits)?;
    if [44, 83, 86, 100, 110, 122, 244].contains(&profile) {
        let has_full_colors = number(&mut bits)? == 3;
        if has_full_colors {
            bits.read(1)?;
        }
        number(&mut bits)?;
        number(&mut bits)?;
        bits.read(1)?;
        let has_scaling = bits.read(1)? == 1;
        let lists = if has_full_colors { 12 } else { 8 };
        for list in 0..if has_scaling { lists } else { 0 } {
            if bits.read(1)? == 1 {
                skip_scaling(&mut bits, if list < 6 { 16 } else { 64 })?;
            }
        }
    }
    number(&mut bits)?;
    let order = number(&mut bits)?;
    if order == 0 {
        number(&mut bits)?;
    } else if order == 1 {
        bits.read(1)?;
        number(&mut bits)?;
        number(&mut bits)?;
        for _ in 0..number(&mut bits)? {
            number(&mut bits)?;
        }
    }
    number(&mut bits)?;
    let gaps = bits.position;
    bits.read(1)?;
    let looks = read_looks(&mut bits).unwrap_or(UNKNOWN);
    unit[gaps / 8] |= 0x80 >> (gaps % 8);
    Some(looks)
}

/// Reads the rest of the description. Without a part about colors, there's nothing to read.
fn read_looks(bits: &mut Bits) -> Option<Looks> {
    number(bits)?;
    number(bits)?;
    let has_only_frames = bits.read(1)? == 1;
    bits.read(if has_only_frames { 1 } else { 2 })?;
    let is_cropped = bits.read(1)? == 1;
    for _ in 0..if is_cropped { 4 } else { 0 } {
        number(bits)?;
    }
    let has_more = bits.read(1)? == 1;
    if !has_more {
        return None;
    }
    const OTHER_SHAPE: u32 = 255;
    if bits.read(1)? == 1 && bits.read(8)? == OTHER_SHAPE {
        bits.read(32)?;
    }
    if bits.read(1)? == 1 {
        bits.read(1)?;
    }
    let has_signal = bits.read(1)? == 1;
    if !has_signal {
        return None;
    }
    bits.read(3)?;
    let is_full_range = bits.read(1)? == 1;
    let has_colors = bits.read(1)? == 1;
    let matrix = if has_colors { bits.read(24)? & 0xff } else { 2 };
    let colors = match matrix {
        1 => Colors::Bt709,
        5 | 6 => Colors::Bt601,
        9 | 10 => Colors::Bt2020,
        _ => Colors::Unknown,
    };
    Some(Looks {
        colors,
        is_full_range,
    })
}

/// Reads a number that takes more bits the larger it is.
fn number(bits: &mut Bits) -> Option<u32> {
    let mut length = 0;
    while bits.read(1)? == 0 {
        length += 1;
    }
    if length < 32 {
        Some((1 << length) - 1 + bits.read(length)?)
    } else {
        None
    }
}

fn skip_scaling(bits: &mut Bits, size: usize) -> Option<()> {
    let mut last: i64 = 8;
    for _ in 0..size {
        let step = i64::from(number(bits)?);
        let step = if step % 2 == 1 {
            (step + 1) / 2
        } else {
            -step / 2
        };
        last = (last + step).rem_euclid(256);
        // From here on, the values repeat.
        if last == 0 {
            break;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::digest::{SHA256, digest};

    use super::*;
    use crate::demux::{Demuxer, Event, Packet, Pieces, SECOND};
    use crate::mp4::Mp4;

    /// Both have the pattern `testsrc2` of ffmpeg, encoded with x264: High profile, CABAC, 8x8
    /// transform, 320x180 pixels, 30 pictures in a second, and a key picture after 15. The first one
    /// has two slices, and only the kinds of B-frames that the library decodes without any
    /// difference.
    const EXACT: &[u8] = include_bytes!("../../tests/linux-exact.mp4");
    /// B-frames that others need, also some around the second key picture, and full-range BT.709.
    const OPEN: &[u8] = include_bytes!("../../tests/linux-open.mp4");

    /// The build of Ubuntu and Debian, in the package `libopenh264-7` or `libopenh264-8`, or another
    /// one that this variable names. Without any, there's nothing to test.
    fn has_library() -> bool {
        if OPENH264.get().is_some() {
            return true;
        }
        let named = std::env::var("TEST_OPENH264").ok();
        let names = [
            named.as_deref().unwrap_or("libopenh264.so.8"),
            "libopenh264.so.7",
        ];
        // SAFETY: the functions that are used are the same in all of these versions.
        let library = names
            .iter()
            .find_map(|name| unsafe { OpenH264::load(name) }.ok());
        let Some(library) = library else {
            eprintln!("H.264 wasn't tested, because OpenH264 isn't installed");
            return false;
        };
        let _ = OPENH264.set(library);
        true
    }

    fn read(file: &[u8]) -> (Track, Vec<Packet>) {
        let mut input = Pieces::default();
        input.push(file);
        input.is_complete = true;
        let (mut reader, mut tracks, mut packets) = (Mp4::new(), vec![], vec![]);
        loop {
            match reader.next(&mut input).unwrap() {
                Event::Header(header) => tracks = header.tracks,
                Event::Packet(packet) => packets.push(packet),
                Event::End => return (tracks.remove(0), packets),
                _ => {}
            }
        }
    }

    fn decode(decoder: &mut dyn Pictures, packets: &[Packet]) -> Vec<Frame> {
        let decode = |packet: &Packet| {
            decoder
                .decode(&packet.data, packet.time)
                .unwrap_or_default()
        };
        let mut frames: Vec<Frame> = packets.iter().flat_map(decode).collect();
        frames.extend(decoder.finish());
        frames
    }

    /// In thirtieths of a second.
    fn times(frames: &[Frame]) -> Vec<i64> {
        frames
            .iter()
            .map(|frame| (frame.time * 30 + SECOND / 2) / SECOND)
            .collect()
    }

    #[test]
    fn decodes_the_same_as_ffmpeg() {
        if !has_library() {
            return;
        }
        let (track, packets) = read(EXACT);
        let mut decoder = pictures(&track).unwrap();
        let frames = decode(&mut *decoder, &packets);
        assert_eq!(times(&frames), Vec::from_iter(0..30));
        assert!(
            frames
                .iter()
                .all(|frame| (frame.width, frame.height) == (320, 180))
        );
        assert!(
            frames
                .iter()
                .all(|frame| frame.colors == Colors::Unknown && !frame.is_full_range)
        );
        let all: Vec<u8> = frames.into_iter().flat_map(|frame| frame.planes).collect();
        let hash: String = digest(&SHA256, &all)
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        // From `ffmpeg -i linux-exact.mp4 -f rawvideo -pix_fmt yuv420p - | sha256sum`.
        assert_eq!(
            hash,
            "f36d09c92c57dccdbe6933d01b74ac814929b01bb6036eb75786ecd1ce1b2b5c"
        );
    }

    #[test]
    fn starts_in_the_middle() {
        if !has_library() {
            return;
        }
        for file in [EXACT, OPEN] {
            let (track, packets) = read(file);
            let mut decoder = pictures(&track).unwrap();
            let all = decode(&mut *decoder, &packets);
            assert_eq!(times(&all), Vec::from_iter(0..30));
            // Some pictures still wait when the reset comes.
            decoder.reset();
            packets[..7]
                .iter()
                .for_each(|it| drop(decoder.decode(&it.data, it.time)));
            decoder.reset();
            let key = packets.iter().rposition(|packet| packet.is_key).unwrap();
            let half = decode(&mut *decoder, &packets[key..]);
            assert_eq!(times(&half), Vec::from_iter(15..30));
            for (frame, same) in half.iter().zip(&all[15..]) {
                assert!(frame.planes == same.planes);
            }
        }
    }

    #[test]
    fn knows_the_colors() {
        if !has_library() {
            return;
        }
        let (track, packets) = read(OPEN);
        let frames = decode(&mut *pictures(&track).unwrap(), &packets);
        assert!(
            frames
                .iter()
                .all(|frame| frame.colors == Colors::Bt709 && frame.is_full_range)
        );
    }

    #[test]
    fn goes_on_after_lost_packets() {
        if !has_library() {
            return;
        }
        for file in [EXACT, OPEN] {
            let (track, mut packets) = read(file);
            packets.remove(4);
            let frames = decode(&mut *pictures(&track).unwrap(), &packets);
            assert_eq!(frames.len(), 29);
            assert!(frames.is_sorted_by_key(|frame| frame.time));
        }
    }

    #[test]
    fn survives_broken_data() {
        if !has_library() {
            return;
        }
        let mut seed = 1_u32;
        let mut random = |end: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as usize % end
        };
        for file in [EXACT, OPEN] {
            let (track, packets) = read(file);
            for length in 0..track.setup.len() {
                let setup = track.setup[..length].to_vec();
                let _ = pictures(&Track {
                    setup,
                    ..track.clone()
                });
            }
            for _ in 0..20 {
                let mut track = track.clone();
                let place = random(track.setup.len());
                track.setup[place] ^= 1 << random(8);
                let Some(mut decoder) = pictures(&track) else {
                    continue;
                };
                for packet in &packets {
                    let mut data = packet.data.clone();
                    let place = random(data.len());
                    data[place] ^= 1 << random(8);
                    data.truncate(random(4 * data.len()));
                    for frame in decoder.decode(&data, packet.time).unwrap_or_default() {
                        let colors = frame.width.div_ceil(2) * frame.height.div_ceil(2);
                        let size = frame.width * frame.height + 2 * colors;
                        assert_eq!(frame.planes.len(), size as usize);
                    }
                }
                decoder.finish();
            }
        }
    }
}
