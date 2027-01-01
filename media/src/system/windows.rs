//! Media Foundation's decoders.
//!
//! The usual ways to find them need the registry and the COM service, which a sandbox may keep
//! away. So this loads their libraries itself, and asks them for the decoders.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::{ManuallyDrop, transmute};
use std::ptr::{copy_nonoverlapping, null_mut};
use std::slice::from_raw_parts;
use std::sync::LazyLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Media::MediaFoundation::{
    CMSAACDecMFT, CMSH264DecoderMFT, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_Float, MFMediaType_Audio, MFMediaType_Video,
    MFNominalRange_0_255, MFSTARTUP_LITE, MFT_INPUT_STREAM_INFO, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_TYPE, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_MixedInterlaceOrProgressive,
    MFVideoTransferMatrix, MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709,
    MFVideoTransferMatrix_BT2020_10, MFVideoTransferMatrix_BT2020_12,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IClassFactory,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{GUID, HRESULT, Interface, PCSTR, PCWSTR, Result as WindowsResult, s, w};

use super::{Colors, Frame, Pictures, Sound};
use crate::demux::{Fields, Time, Track};
use crate::pictures::Broken;
use crate::sound::Samples;

/// Media Foundation counts time in steps of 100 nanoseconds.
const STEP: Time = 100;
/// For one packet. Decoders keep at most 16 pictures back, but a hostile packet can hold many.
const MOST_OUTPUTS: usize = 64;
/// More than a decoder can keep back.
const MOST_TIMES: usize = 256;

/// The process is in the sandbox from its first instruction, so there's no better moment to load
/// something than when it's needed.
pub fn prepare() {}

pub fn pictures(track: &Track) -> Option<Box<dyn Pictures>> {
    Some(Box::new(H264::new(&track.setup)?))
}

pub fn sound(track: &Track) -> Option<Box<dyn Sound>> {
    Some(Box::new(Aac::new(track)?))
}

pub(crate) fn library(name: PCWSTR) -> Option<HMODULE> {
    // SAFETY: the name ends with a zero, and only Windows itself can put libraries in System32.
    unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()
}

/// # Safety
/// `F` has to be the type of a pointer to the function with this name.
pub(crate) unsafe fn function<F: Copy>(library: HMODULE, name: PCSTR) -> Option<F> {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: the name ends with a zero, and libraries are never unloaded here. The caller made
    // sure that the type is right.
    unsafe { GetProcAddress(library, name).map(|function| std::mem::transmute_copy(&function)) }
}

pub(crate) struct MediaFoundation {
    create_type: unsafe extern "system" fn(*mut Option<IMFMediaType>) -> HRESULT,
    create_sample: unsafe extern "system" fn(*mut Option<IMFSample>) -> HRESULT,
    create_buffer: unsafe extern "system" fn(u32, u32, *mut Option<IMFMediaBuffer>) -> HRESULT,
}

/// Some editions of Windows come without it. If it was linked in the usual way, this whole program
/// wouldn't start there. It's never shut down, because it's needed until the process ends.
pub(crate) static MEDIA_FOUNDATION: LazyLock<Option<MediaFoundation>> = LazyLock::new(|| {
    let library = library(w!("mfplat.dll"))?;
    // SAFETY: the types are those in mfapi.h, where the pointers are to an interface or null.
    unsafe {
        let start: unsafe extern "system" fn(u32, u32) -> HRESULT =
            function(library, s!("MFStartup"))?;
        start(MF_VERSION, MFSTARTUP_LITE).ok().ok()?;
        Some(MediaFoundation {
            create_type: function(library, s!("MFCreateMediaType"))?,
            create_sample: function(library, s!("MFCreateSample"))?,
            create_buffer: function(library, s!("MFCreateAlignedMemoryBuffer"))?,
        })
    }
});

impl MediaFoundation {
    pub(crate) fn media_type(&self) -> Option<IMFMediaType> {
        let mut media_type = None;
        // SAFETY: the pointer is to a local variable, which can hold the new interface.
        unsafe { (self.create_type)(&mut media_type) }.ok().ok()?;
        media_type
    }

    fn sample(&self, size: u32, alignment: u32) -> Option<(IMFSample, IMFMediaBuffer)> {
        let (mut sample, mut buffer) = (None, None);
        // The function wants one less than the alignment.
        let alignment = alignment.max(16).next_power_of_two() - 1;
        // SAFETY: the pointers are to local variables, which can hold the new interfaces.
        unsafe {
            (self.create_sample)(&mut sample).ok().ok()?;
            (self.create_buffer)(size, alignment, &mut buffer)
                .ok()
                .ok()?;
            let (sample, buffer) = (sample?, buffer?);
            sample.AddBuffer(&buffer).ok()?;
            Some((sample, buffer))
        }
    }
}

/// Keeps COM ready on this thread.
pub(crate) struct Com;

impl Com {
    pub(crate) fn new() -> Option<Self> {
        // SAFETY: each call that works is followed by one of `CoUninitialize`, on the same thread,
        // because what holds this can't be sent to another one.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .ok()?;
        Some(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: see above.
        unsafe { CoUninitialize() };
    }
}

/// Gets the format of the output, its time and its data.
type Take<'a> = &'a mut dyn FnMut(&IMFMediaType, i64, &[u8]) -> Option<()>;

/// A decoder of Media Foundation. It has one input and one output, which both have the number 0.
struct Transform {
    transform: IMFTransform,
    media_foundation: &'static MediaFoundation,
    input: MFT_INPUT_STREAM_INFO,
    /// The kind of output that is wanted.
    output: GUID,
    /// Goes last, because the others need it.
    _com: Com,
}

impl Transform {
    fn new(
        name: PCWSTR,
        class: &GUID,
        output: GUID,
        describe: impl FnOnce(&IMFMediaType) -> WindowsResult<()>,
    ) -> Option<Self> {
        type GetClassObject =
            unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

        let com = Com::new()?;
        let media_foundation = MEDIA_FOUNDATION.as_ref()?;
        let library = library(name)?;
        let mut factory = null_mut();
        // SAFETY: the type is that of every function with this name. When it works, it stores a new
        // reference to the interface that it was asked for.
        let transform: IMFTransform = unsafe {
            let get_class: GetClassObject = function(library, s!("DllGetClassObject"))?;
            get_class(class, &IClassFactory::IID, &mut factory)
                .ok()
                .ok()?;
            if factory.is_null() {
                return None;
            }
            IClassFactory::from_raw(factory).CreateInstance(None).ok()?
        };
        let input = media_foundation.media_type()?;
        describe(&input).ok()?;
        let mut this = Self {
            transform,
            media_foundation,
            input: MFT_INPUT_STREAM_INFO::default(),
            output,
            _com: com,
        };
        // SAFETY: the pointer is to a field that isn't used by anything else.
        unsafe {
            this.transform.SetInputType(0, &input, 0).ok()?;
            this.choose_output()?;
            this.transform.GetInputStreamInfo(0, &mut this.input).ok()?;
        }
        this.tell(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING)?;
        this.tell(MFT_MESSAGE_NOTIFY_START_OF_STREAM)?;
        Some(this)
    }

    fn tell(&self, message: MFT_MESSAGE_TYPE) -> Option<()> {
        // SAFETY: none of the messages here has a parameter.
        unsafe { self.transform.ProcessMessage(message, 0) }.ok()
    }

    /// The decoder offers formats that fit what it has seen so far.
    fn choose_output(&self) -> Option<()> {
        for index in 0.. {
            // SAFETY: the calls take no pointers that could be wrong. The list ends with an error.
            unsafe {
                let offered = self.transform.GetOutputAvailableType(0, index).ok()?;
                if offered.GetGUID(&MF_MT_SUBTYPE) == Ok(self.output) {
                    return self.transform.SetOutputType(0, &offered, 0).ok();
                }
            }
        }
        None
    }

    /// Gives a packet to the decoder, and everything that is ready then to `take`.
    fn decode(&self, data: &[u8], time: i64, take: Take) -> Option<()> {
        let length = u32::try_from(data.len()).ok()?;
        let size = length.max(self.input.cbSize);
        let (sample, buffer) = self.media_foundation.sample(size, self.input.cbAlignment)?;
        let mut start = null_mut();
        // SAFETY: the buffer is new and at least as large as the data, and `start` is only used
        // while it's locked. The decoder gets its own reference to the sample.
        unsafe {
            buffer.Lock(&mut start, None, None).ok()?;
            copy_nonoverlapping(data.as_ptr(), start, data.len());
            buffer.Unlock().ok()?;
            buffer.SetCurrentLength(length).ok()?;
            sample.SetSampleTime(time).ok()?;
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_NOTACCEPTING => {
                    self.collect(take)?;
                    self.transform.ProcessInput(0, &sample, 0).ok()?;
                }
                Err(_) => return None,
            }
        }
        self.collect(take)
    }

    fn collect(&self, take: Take) -> Option<()> {
        for _ in 0..MOST_OUTPUTS {
            // SAFETY: the call takes no pointers.
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }.ok()?;
            let makes_samples =
                MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
            let sample = if info.dwFlags & makes_samples as u32 != 0 {
                None
            } else {
                Some(
                    self.media_foundation
                        .sample(info.cbSize, info.cbAlignment)?
                        .0,
                )
            };
            let mut outputs = [MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(sample),
                ..Default::default()
            }];
            // SAFETY: the sample is large enough, or missing if the decoder makes its own.
            let result = unsafe { self.transform.ProcessOutput(0, &mut outputs, &mut 0) };
            // Both belong to the caller now, whoever made them.
            let [output] = outputs;
            drop(ManuallyDrop::into_inner(output.pEvents));
            let sample = ManuallyDrop::into_inner(output.pSample);
            match result {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Some(()),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.choose_output()?;
                    continue;
                }
                Err(_) => return None,
            }
            if let Some(sample) = sample {
                self.pass_on(&sample, take)?;
            }
        }
        None
    }

    fn pass_on(&self, sample: &IMFSample, take: Take) -> Option<()> {
        let (mut start, mut length) = (null_mut(), 0);
        // SAFETY: the pointers are to local variables. While the buffer is locked, `start` points to
        // `length` bytes that the decoder has written and doesn't change any more.
        unsafe {
            let format = self.transform.GetOutputCurrentType(0).ok()?;
            let time = sample.GetSampleTime().unwrap_or(0);
            let buffer = sample.ConvertToContiguousBuffer().ok()?;
            buffer.Lock(&mut start, None, Some(&mut length)).ok()?;
            let taken = if length > 0 {
                take(&format, time, from_raw_parts(start, length as usize))
            } else {
                Some(())
            };
            buffer.Unlock().ok()?;
            taken
        }
    }
}

struct H264 {
    transform: Transform,
    /// What all pictures have in common, with start codes.
    setup: Vec<u8>,
    needs_setup: bool,
    /// How many bytes the length before each unit has.
    length_size: usize,
    /// The times of packets whose pictures haven't come out yet, as the decoder knows them and in
    /// full.
    times: VecDeque<(i64, Time)>,
}

impl H264 {
    fn new(setup: &[u8]) -> Option<Self> {
        let (setup, length_size) = read_setup(setup)?;
        let transform = Transform::new(
            w!("msmpeg2vdec.dll"),
            &CMSH264DecoderMFT,
            MFVideoFormat_NV12,
            |input| {
                let interlacing = MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32;
                // The decoder finds the size itself, and what the file says may be wrong.
                // SAFETY: the references are to constants, which the calls copy.
                unsafe {
                    input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    input.SetUINT32(&MF_MT_INTERLACE_MODE, interlacing)
                }
            },
        )?;
        Some(Self {
            transform,
            setup,
            needs_setup: true,
            length_size,
            times: VecDeque::new(),
        })
    }
}

impl Pictures for H264 {
    fn decode(&mut self, data: &[u8], time: Time) -> Result<Vec<Frame>, Broken> {
        let mut input = if self.needs_setup {
            self.setup.clone()
        } else {
            vec![]
        };
        let start = input.len();
        add_units(&mut input, data, self.length_size).ok_or(Broken)?;
        if input.len() == start {
            return Ok(vec![]);
        }
        self.needs_setup = false;
        let short_time = time.div_euclid(STEP);
        if self.times.len() == MOST_TIMES {
            self.times.pop_front();
        }
        self.times.push_back((short_time, time));

        let mut frames = vec![];
        let decoded = self
            .transform
            .decode(&input, short_time, &mut |format, time, data| {
                frames.push(frame(format, full_time(&mut self.times, time), data)?);
                Some(())
            });
        if decoded.is_none() {
            // The next packet may still work, but not after an error that stays in the decoder.
            self.reset();
            return Err(Broken);
        }
        Ok(frames)
    }

    fn finish(&mut self) -> Vec<Frame> {
        let mut frames = vec![];
        let _ = self.transform.tell(MFT_MESSAGE_COMMAND_DRAIN);
        let _ = self.transform.collect(&mut |format, time, data| {
            frames.push(frame(format, full_time(&mut self.times, time), data)?);
            Some(())
        });
        self.reset();
        frames
    }

    fn reset(&mut self) {
        let _ = self.transform.tell(MFT_MESSAGE_COMMAND_FLUSH);
        self.times.clear();
        self.needs_setup = true;
    }
}

fn full_time(times: &mut VecDeque<(i64, Time)>, short_time: i64) -> Time {
    let index = times.iter().position(|(short, _)| *short == short_time);
    index
        .and_then(|index| times.remove(index))
        .map_or(short_time.saturating_mul(STEP), |(_, time)| time)
}

/// Reads the content of `avcC`: the units that all pictures have in common, and how many bytes the
/// lengths in packets have.
fn read_setup(setup: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut fields = Fields(setup);
    let &[_version, profile, _, _, length_size] = fields.take(5).ok()?.first_chunk()?;
    // Baseline, main and high. The decoder knows nothing with more bits or more color.
    if !matches!(profile, 66 | 77 | 100) {
        return None;
    }
    let mut units = vec![];
    // First come the sequence parameter sets, then the picture parameter sets.
    for mask in [0x1F, 0xFF] {
        for _ in 0..fields.u8().ok()? & mask {
            let length = fields.u16().ok()?;
            add_unit(&mut units, fields.take(length.into()).ok()?);
        }
    }
    Some((units, usize::from(length_size & 3) + 1))
}

/// In files, each unit comes after its length. The decoder wants a start code instead.
fn add_units(output: &mut Vec<u8>, data: &[u8], length_size: usize) -> Option<()> {
    let mut fields = Fields(data);
    while !fields.is_empty() {
        let length = fields.take(length_size).ok()?;
        let length = length
            .iter()
            .fold(0, |length, byte| length << 8 | usize::from(*byte));
        add_unit(output, fields.take(length).ok()?);
    }
    Some(())
}

fn add_unit(output: &mut Vec<u8>, unit: &[u8]) {
    if !unit.is_empty() {
        output.extend([0, 0, 0, 1]);
        output.extend(unit);
    }
}

fn frame(format: &IMFMediaType, time: Time, data: &[u8]) -> Option<Frame> {
    let mut area = [0; size_of::<MFVideoArea>()];
    // SAFETY: the references are to constants and to `area`, whose size is passed along. Any bytes
    // are a valid `MFVideoArea`.
    let (size, stride, area, matrix, range) = unsafe {
        let has_area = format
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None)
            .is_ok();
        (
            format.GetUINT64(&MF_MT_FRAME_SIZE).ok()?,
            format.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok(),
            has_area.then_some(transmute::<[u8; size_of::<MFVideoArea>()], MFVideoArea>(
                area,
            )),
            format.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0),
            format.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or(0),
        )
    };
    let (full_width, full_height) = ((size >> 32) as u32, size as u32);
    // The picture is only a part of what was decoded, whose size is a multiple of 16.
    let (left, top, width, height) = match area {
        Some(area) => (
            area.OffsetX.value.try_into().ok()?,
            area.OffsetY.value.try_into().ok()?,
            area.Area.cx.try_into().ok()?,
            area.Area.cy.try_into().ok()?,
        ),
        None => (0, 0, full_width, full_height),
    };
    let stride = stride.unwrap_or(full_width) as usize;
    let planes = planes(
        data,
        stride,
        full_height as usize,
        (left, top),
        (width, height),
    )?;
    #[expect(
        non_upper_case_globals,
        reason = "these are the names in Microsoft's headers"
    )]
    let colors = match MFVideoTransferMatrix(matrix as i32) {
        MFVideoTransferMatrix_BT601 => Colors::Bt601,
        MFVideoTransferMatrix_BT709 => Colors::Bt709,
        MFVideoTransferMatrix_BT2020_10 | MFVideoTransferMatrix_BT2020_12 => Colors::Bt2020,
        _ => Colors::Unknown,
    };
    let is_full_range = range == MFNominalRange_0_255.0 as u32;
    Some(Frame {
        time,
        width,
        height,
        planes,
        colors,
        is_full_range,
    })
}

/// Cuts the picture out of NV12, where the two values for color take turns, and there may be space
/// after each row and after the last one.
fn planes(
    data: &[u8],
    stride: usize,
    full_height: usize,
    (left, top): (u32, u32),
    (width, height): (u32, u32),
) -> Option<Vec<u8>> {
    let [left, top, width, height] = [left, top, width, height].map(|value| value as usize);
    // The format may say 1080 rows where the memory has 1088.
    let fits = |rows: &usize| {
        let size = stride
            .checked_mul(*rows)
            .and_then(|size| size.checked_mul(3));
        size.is_some_and(|size| size / 2 <= data.len())
    };
    let rows = [full_height.next_multiple_of(16), full_height]
        .into_iter()
        .find(fits)?;
    if width == 0 || height == 0 || left + width > stride || top + height > rows {
        return None;
    }
    let (half_width, half_height) = (width.div_ceil(2), height.div_ceil(2));
    let mut planes = Vec::with_capacity(width * height + 2 * half_width * half_height);
    for row in top..top + height {
        planes.extend(data.get(row * stride + left..)?.get(..width)?);
    }
    for color in 0..2 {
        for row in top / 2..top / 2 + half_height {
            let pairs = data
                .get((rows + row) * stride + left / 2 * 2..)?
                .get(..half_width * 2)?;
            planes.extend(pairs.as_chunks::<2>().0.iter().map(|pair| pair[color]));
        }
    }
    Some(planes)
}

struct Aac {
    transform: Transform,
    /// The decoder wants times, but only the order of packets matters here.
    time: i64,
    packet_length: i64,
}

impl Aac {
    fn new(track: &Track) -> Option<Self> {
        let (rate, channels) = read_sound_setup(&track.setup)?;
        // Some files leave the channels to a list that comes later.
        let channels = if channels == 0 {
            track.channels
        } else {
            channels
        };
        // The end of `HEAACWAVEINFO`. Zeros mean packets without headers, and an unknown profile.
        let mut setup = vec![0; 12];
        setup.extend(&track.setup);
        let transform = Transform::new(
            // Before Windows 8, it was in msmpeg2adec.dll.
            w!("MSAudDecMFT.dll"),
            &CMSAACDecMFT,
            MFAudioFormat_Float,
            |input| {
                // SAFETY: the references are to values that the calls copy.
                unsafe {
                    input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                    input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
                    input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                    input.SetBlob(&MF_MT_USER_DATA, &setup)
                }
            },
        )?;
        // Each packet has 1024 samples.
        let packet_length = (1024 * 10_000_000_i64).checked_div(rate.into())?;
        Some(Self {
            transform,
            time: 0,
            packet_length,
        })
    }
}

impl Sound for Aac {
    fn decode(&mut self, data: &[u8]) -> Option<Samples> {
        if data.is_empty() {
            return None;
        }
        let mut samples = Samples::default();
        let decoded = self
            .transform
            .decode(data, self.time, &mut |format, _, data| {
                // SAFETY: the references are to constants.
                let (channels, rate) = unsafe {
                    (
                        format.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok()? as usize,
                        format.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).ok()?,
                    )
                };
                // These don't fit together with the new ones.
                if (samples.channels, samples.rate) != (channels, rate) {
                    samples = Samples {
                        values: vec![],
                        channels,
                        rate,
                    };
                }
                samples
                    .values
                    .extend(data.as_chunks().0.iter().copied().map(f32::from_le_bytes));
                Some(())
            });
        self.time += self.packet_length;
        if decoded.is_none() {
            self.reset();
        }
        decoded.map(|()| samples)
    }

    fn reset(&mut self) {
        let _ = self.transform.tell(MFT_MESSAGE_COMMAND_FLUSH);
        self.time = 0;
    }
}

/// Reads the rate and the number of channels from the AudioSpecificConfig. For HE-AAC, the decoder
/// wants those before its two extensions, and files often only have those after them.
fn read_sound_setup(setup: &[u8]) -> Option<(u32, u32)> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8000, 7350,
    ];
    const LOW_COMPLEXITY: u32 = 2;
    const EXTENSIONS: [u32; 2] = [5, 29];

    // What is read here has at most 82 bits.
    let mut start = [0; 16];
    start
        .iter_mut()
        .zip(setup)
        .for_each(|(to, from)| *to = *from);
    let mut bits = u128::from_be_bytes(start);
    let mut read = |count: u32| {
        let value = (bits >> (128 - count)) as u32;
        bits <<= count;
        value
    };
    let kind = read(5);
    let rate = match read(4) {
        15 => read(24),
        index => *RATES.get(index as usize)?,
    };
    let channels = read(4);
    let kind = if EXTENSIONS.contains(&kind) {
        if read(4) == 15 {
            read(24);
        }
        read(5)
    } else {
        kind
    };
    // The decoder knows no other kind.
    (kind == LOW_COMPLEXITY).then_some((rate, channels))
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::*;
    use crate::demux::{Demuxer, Event, Packet, Pieces, SECOND};
    use crate::mp4::Mp4;

    /// 30 pictures of 320x180 pixels, with a key picture at the start and one after 15 of them. They
    /// are red, green and blue, and the last quarter gets brighter with each picture.
    const VIDEO: &[u8] = include_bytes!("../../tests/windows-h264.mp4");
    /// Three white pictures of 64x64 pixels.
    const FULL_RANGE: &[u8] = include_bytes!("../../tests/windows-full-range.mp4");
    /// Half a second with a tone of 440 Hz on the left, and nothing on the right.
    const SOUND: &[u8] = include_bytes!("../../tests/windows-aac.mp4");

    fn read(file: &[u8]) -> (Track, Vec<Packet>) {
        let mut input = Pieces::default();
        input.push(file);
        input.is_complete = true;
        let mut demuxer = Mp4::new();
        let (mut track, mut packets) = (None, vec![]);
        loop {
            match demuxer.next(&mut input).expect("the sample can't be read") {
                Event::Header(header) => track = header.tracks.into_iter().next(),
                Event::Packet(packet) => packets.push(packet),
                Event::End => return (track.expect("the sample has no track"), packets),
                _ => {}
            }
        }
    }

    fn open_video(track: &Track) -> Box<dyn Pictures> {
        pictures(track).expect("this Windows has no decoder for H.264")
    }

    fn open_sound(track: &Track) -> Box<dyn Sound> {
        sound(track).expect("this Windows has no decoder for AAC")
    }

    fn decode_all(decoder: &mut dyn Pictures, packets: &[Packet]) -> Vec<Frame> {
        let mut frames = vec![];
        for packet in packets {
            frames.extend(
                decoder
                    .decode(&packet.data, packet.time)
                    .expect("a packet is broken"),
            );
        }
        frames.extend(decoder.finish());
        frames
    }

    /// The brightness and both values for color.
    fn pixel(frame: &Frame, x: usize, y: usize) -> [u8; 3] {
        let (width, height) = (frame.width as usize, frame.height as usize);
        let (half_width, half_height) = (width.div_ceil(2), height.div_ceil(2));
        let color = width * height + y / 2 * half_width + x / 2;
        [y * width + x, color, color + half_width * half_height].map(|at| frame.planes[at])
    }

    #[track_caller]
    fn assert_pixel(frame: &Frame, (x, y): (usize, usize), expected: [u8; 3]) {
        let found = pixel(frame, x, y);
        let is_close = found
            .iter()
            .zip(expected)
            .all(|(found, value)| found.abs_diff(value) <= 4);
        assert!(is_close, "{found:?} instead of {expected:?} at {x}, {y}");
    }

    /// The pictures of `VIDEO` from `first` on, whose times are later by `shift`.
    #[track_caller]
    fn assert_video(frames: &[Frame], first: usize, shift: Time) {
        assert_eq!(frames.len(), 30 - first);
        for (frame, index) in frames.iter().zip(first..) {
            assert_eq!(frame.time, index as Time * SECOND / 30 + shift);
            assert_eq!((frame.width, frame.height), (320, 180));
            assert_eq!(frame.planes.len(), 320 * 180 * 3 / 2);
            let gray = [40 + 6 * index as u8, 128, 128];
            assert_pixel(frame, (2, 2), [63, 102, 240]);
            assert_pixel(frame, (317, 2), [173, 42, 26]);
            assert_pixel(frame, (2, 177), [32, 240, 118]);
            assert_pixel(frame, (240, 135), gray);
            assert_pixel(frame, (317, 177), gray);
        }
    }

    /// The same damage each time.
    fn damage(data: &mut [u8], seed: &mut u32) {
        for _ in 0..3 {
            *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let index = *seed as usize >> 8;
            if let Some(length) = data.len().checked_sub(1) {
                data[index % (length + 1)] ^= *seed as u8 | 1;
            }
        }
    }

    #[test]
    fn decodes_pictures_in_order() {
        let (track, packets) = read(VIDEO);
        assert!(!packets.is_sorted_by_key(|packet| packet.time));
        assert_video(&decode_all(&mut *open_video(&track), &packets), 0, 0);
    }

    #[test]
    fn keeps_times_before_the_start() {
        let (track, mut packets) = read(VIDEO);
        packets
            .iter_mut()
            .for_each(|packet| packet.time -= SECOND / 2);
        assert_video(
            &decode_all(&mut *open_video(&track), &packets),
            0,
            -SECOND / 2,
        );
    }

    #[test]
    fn starts_again_after_a_reset() {
        let (track, packets) = read(VIDEO);
        let mut decoder = open_video(&track);
        for packet in &packets[..10] {
            decoder.decode(&packet.data, packet.time).unwrap();
        }
        decoder.reset();
        assert_video(&decode_all(&mut *decoder, &packets[15..]), 15, 0);
        // The end is also followed by a new start.
        assert_video(&decode_all(&mut *decoder, &packets), 0, 0);
    }

    #[test]
    fn reads_colors() {
        let (track, packets) = read(FULL_RANGE);
        let frames = decode_all(&mut *open_video(&track), &packets);
        assert_eq!(frames.len(), 3);
        for frame in &frames {
            assert_eq!((frame.width, frame.height), (64, 64));
            assert_pixel(frame, (32, 32), [250, 128, 128]);
            assert_eq!((frame.colors, frame.is_full_range), (Colors::Bt601, true));
        }
        let (track, packets) = read(VIDEO);
        for frame in decode_all(&mut *open_video(&track), &packets) {
            assert_eq!((frame.colors, frame.is_full_range), (Colors::Bt709, false));
        }
    }

    #[test]
    fn decodes_on_several_threads() {
        let (track, packets) = read(VIDEO);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert_video(&decode_all(&mut *open_video(&track), &packets), 0, 0);
                });
            }
        });
    }

    #[test]
    fn survives_broken_pictures() {
        let (track, packets) = read(VIDEO);
        let mut decoder = open_video(&track);
        let mut seed = 1;
        for _ in 0..20 {
            for packet in &packets {
                let mut data = packet.data.clone();
                damage(&mut data, &mut seed);
                let _ = decoder.decode(&data, packet.time);
            }
            decoder.finish();
        }
        assert_video(&decode_all(&mut *decoder, &packets), 0, 0);
    }

    #[test]
    fn refuses_wrong_lengths() {
        let (track, packets) = read(VIDEO);
        let mut decoder = open_video(&track);
        let data = &packets[0].data;
        assert!(decoder.decode(&data[..data.len() - 1], 0).is_err());
        assert!(decoder.decode(&[0xFF; 4], 0).is_err());
        assert!(decoder.decode(&[0, 0], 0).is_err());
        assert!(
            decoder
                .decode(&[0; 8], 0)
                .is_ok_and(|frames| frames.is_empty())
        );
        for length in 0..track.setup.len() {
            // What follows the lists is only needed for more bits.
            if let Some((units, _)) = read_setup(&track.setup[..length]) {
                assert_eq!(
                    Some(units),
                    read_setup(&track.setup).map(|(units, _)| units)
                );
            }
        }
    }

    #[test]
    fn decodes_sound() {
        let (track, packets) = read(SOUND);
        let mut decoder = open_sound(&track);
        let mut decode = || {
            let mut left = vec![];
            for samples in packets
                .iter()
                .filter_map(|packet| decoder.decode(&packet.data))
            {
                if samples.values.is_empty() {
                    continue;
                }
                assert_eq!((samples.channels, samples.rate), (2, 44_100));
                for pair in samples.values.as_chunks::<2>().0 {
                    left.push(pair[0]);
                    assert!(pair[1].abs() < 0.01);
                }
            }
            decoder.reset();
            left
        };
        for _ in 0..2 {
            let left = decode();
            // The decoder may keep a few packets back.
            assert!(
                (18 * 1024..=23 * 1024).contains(&left.len()),
                "{} samples",
                left.len()
            );
            // How much of the tone is in the middle, whatever its phase is.
            let middle = &left[4096..12_288];
            let part = |wave: fn(f32) -> f32| {
                let sample =
                    |(at, value): (usize, &f32)| wave(TAU * 440. / 44_100. * at as f32) * value;
                middle.iter().enumerate().map(sample).sum::<f32>() * 2. / middle.len() as f32
            };
            let loudness = part(f32::sin).hypot(part(f32::cos));
            assert!((loudness - 0.5).abs() < 0.05, "{loudness}");
        }
    }

    #[test]
    fn survives_broken_sound() {
        let (track, packets) = read(SOUND);
        let mut decoder = open_sound(&track);
        let mut seed = 1;
        for _ in 0..20 {
            for packet in &packets {
                let mut data = packet.data.clone();
                damage(&mut data, &mut seed);
                let _ = decoder.decode(&data);
            }
        }
        assert!(decoder.decode(&[]).is_none());
        decoder.reset();
        let samples = packets
            .iter()
            .filter_map(|packet| decoder.decode(&packet.data));
        assert!(samples.map(|samples| samples.values.len()).sum::<usize>() >= 18 * 1024 * 2);
    }

    #[test]
    fn reads_the_setup_of_sound() {
        assert_eq!(read_sound_setup(&[0x12, 0x10]), Some((44_100, 2)));
        // HE-AAC in both versions, with 24000 Hz before the extension and 48000 Hz after it.
        assert_eq!(
            read_sound_setup(&[0x2B, 0x11, 0x88, 0x00]),
            Some((24_000, 2))
        );
        assert_eq!(
            read_sound_setup(&[0xEB, 0x09, 0x88, 0x00]),
            Some((24_000, 1))
        );
        // The main profile, a rate that doesn't exist, and nothing at all.
        assert_eq!(read_sound_setup(&[0x0A, 0x10]), None);
        assert_eq!(read_sound_setup(&[0x16, 0x90]), None);
        assert_eq!(read_sound_setup(&[]), None);
    }

    #[test]
    fn cuts_out_the_picture() {
        // Six rows of brightness that take up 16, and three rows for color.
        let mut data = vec![0; 8 * 16 * 3 / 2];
        for y in 0..6 {
            for x in 0..8 {
                data[y * 8 + x] = (y * 10 + x) as u8;
                data[(16 + y / 2) * 8 + x] = (100 + y / 2 * 10 + x) as u8;
            }
        }
        let expected = [
            22, 23, 24, 32, 33, 34, 42, 43, 44, 112, 114, 122, 124, 113, 115, 123, 125,
        ];
        assert_eq!(
            planes(&data, 8, 6, (2, 2), (3, 3)).as_deref(),
            Some(&expected[..])
        );
        assert_eq!(planes(&data, 8, 6, (6, 0), (4, 4)), None);
        assert_eq!(planes(&data, 8, 32, (0, 0), (8, 8)), None);
        assert_eq!(planes(&data, 8, 6, (0, 0), (0, 0)), None);
        assert_eq!(
            planes(&data, usize::MAX, usize::MAX - 16, (0, 0), (8, 8)),
            None
        );
    }
}
