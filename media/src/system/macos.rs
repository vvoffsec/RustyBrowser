//! H.264 through VideoToolbox and AAC through AudioToolbox, which are parts of macOS.
//!
//! H.264 is decoded by the processor inside of this process. The graphics chip would be faster, but
//! it's only reachable through services outside of the sandbox.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{NonNull, null, null_mut};
use std::sync::{Arc, Mutex, PoisonError};

use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
    AudioConverterReset, AudioConverterSetProperty, AudioFormatGetProperty, AudioFormatInfo,
    kAudioConverterDecompressionMagicCookie, kAudioConverterOutputChannelLayout,
    kAudioFormatProperty_FirstPlayableFormatFromList, kAudioFormatProperty_FormatList,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioChannelBitmap, AudioChannelDescription, AudioChannelFlags,
    AudioChannelLayout, AudioFormatListItem, AudioStreamBasicDescription,
    AudioStreamPacketDescription, kAudioChannelLayoutTag_MPEG_3_0_A,
    kAudioChannelLayoutTag_MPEG_5_0_A, kAudioChannelLayoutTag_MPEG_5_1_A,
    kAudioChannelLayoutTag_MPEG_7_1_A, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, Type,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, CMVideoFormatDescriptionGetCleanAperture,
    CMVideoFormatDescriptionGetDimensions, kCMBlockBufferAssureMemoryNowFlag,
    kCMFormatDescriptionExtension_FullRangeVideo, kCMFormatDescriptionExtension_YCbCrMatrix,
    kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4, kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2,
    kCMFormatDescriptionYCbCrMatrix_ITU_R_2020, kCMTimeInvalid,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidthOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
};

use super::{Colors, Frame, Pictures, Sound};
use crate::demux::{Fields, SECOND, Step, Stop, Time, Track};
use crate::pictures::Broken;
use crate::sound::Samples;

/// Decodes a black picture and a moment of silence. The system loads its decoders when they're
/// first used, which needs files and services that the sandbox keeps away.
pub fn prepare() {
    const PICTURE_SETUP: &[u8] =
        b"\x01\x4d\x40\x0a\xff\xe1\x00\x16\x67\x4d\x40\x0a\xdc\x42\x6c\x04\
        \x40\x00\x00\x03\x00\x40\x00\x00\x03\x00\x83\xc4\x89\xe0\x01\x00\x05\x68\xee\x0f\x2c\x80";
    const PICTURE: &[u8] = b"\x00\x00\x00\x20\x65\x88\x84\x04\xbf\xfe\xf7\xad\xdf\x81\x4d\xc3\x2b\
        \x35\x6b\xba\x57\x38\xb4\x95\xad\xe4\x03\x93\x2d\xb0\x44\xd4\x56\x9e\x2e\xf7";
    const SOUND_SETUP: &[u8] = b"\x12\x10";
    const SILENCE: &[u8] = b"\x21\x10\x04\x60\x8c\x1c";
    // If this fails, opening a decoder will fail too, and the page hears about it then.
    if let Some(mut decoder) = H264::new(PICTURE_SETUP) {
        let _ = decoder.decode(PICTURE, 0);
    }
    if let Some(mut decoder) = Aac::new(SOUND_SETUP) {
        let _ = decoder.decode(SILENCE);
    }
}

pub fn pictures(track: &Track) -> Option<Box<dyn Pictures>> {
    Some(Box::new(H264::new(&track.setup)?))
}

pub fn sound(track: &Track) -> Option<Box<dyn Sound>> {
    Some(Box::new(Aac::new(&track.setup)?))
}

/// Takes over an object from a function that has "Create" in its name, so that the caller has to
/// release it.
///
/// # Safety
///
/// If the status is zero, `made` has to be null or such an object, and nothing else may release it.
unsafe fn owned<T: Type>(status: i32, made: *const T) -> Option<CFRetained<T>> {
    let made = NonNull::new(made.cast_mut()).filter(|_| status == 0)?;
    // SAFETY: the caller promises it.
    Some(unsafe { CFRetained::from_raw(made) })
}

/// In pixels: 8K, as for the other decoders.
const MOST_PIXELS: i64 = 7680 * 4320;

/// How many pictures wait until it's clear that none of those which follow is shown earlier. The
/// decoder gives pictures out in the order of the file. H.264 allows up to 16, but encoders use at
/// most 4, and waiting for more would hold up live videos.
const REORDERED: usize = 4;

/// The kinds of units inside of a packet that matter here.
const SEQUENCE_PARAMETERS: u8 = 7;
const PICTURE_PARAMETERS: u8 = 8;

/// What the decoder needs before the first picture: size, colors and which tools are used.
#[derive(Default, PartialEq)]
struct Parameters {
    sequence: Vec<Vec<u8>>,
    picture: Vec<Vec<u8>>,
}

impl Parameters {
    /// Reads the content of `avcC`. Also returns how many bytes the length of each unit has.
    fn read(setup: &[u8]) -> Step<(Self, usize)> {
        let mut fields = Fields(setup);
        fields.take(4)?;
        let length_size = usize::from(fields.u8()? & 3) + 1;
        if length_size == 3 {
            return Err(Stop::Broken("lengths can't have three bytes"));
        }
        let mut list = |mask: u8| -> Step<Vec<Vec<u8>>> {
            let count = fields.u8()? & mask;
            (0..count)
                .map(|_| {
                    let length = fields.u16()?;
                    Ok(fields.take(length.into())?.to_vec())
                })
                .collect()
        };
        Ok((
            Self {
                sequence: list(0x1F)?,
                picture: list(0xFF)?,
            },
            length_size,
        ))
    }

    /// Finds those that some files repeat in packets, or only have there.
    fn find(data: &[u8], length_size: usize) -> Step<Self> {
        let mut found = Self::default();
        let mut fields = Fields(data);
        while !fields.is_empty() {
            let length = fields.take(length_size)?;
            let length = length
                .iter()
                .fold(0, |sum, &byte| (sum << 8) | usize::from(byte));
            let unit = fields.take(length)?;
            match unit.first().ok_or(Stop::Broken("a unit is empty"))? & 0x1F {
                SEQUENCE_PARAMETERS => found.sequence.push(unit.to_vec()),
                PICTURE_PARAMETERS => found.picture.push(unit.to_vec()),
                _ => {}
            }
        }
        Ok(found)
    }

    fn are_complete(&self) -> bool {
        !self.sequence.is_empty() && !self.picture.is_empty()
    }

    fn describe(&self, length_size: usize) -> Option<CFRetained<CMFormatDescription>> {
        let units = || self.sequence.iter().chain(&self.picture);
        if !self.are_complete() || units().any(Vec::is_empty) {
            return None;
        }
        let mut starts: Vec<_> = units().map(|unit| NonNull::from(&unit[0])).collect();
        let mut lengths: Vec<_> = units().map(Vec::len).collect();
        let mut format = null();
        // SAFETY: both lists have as many entries as the call says, and the units outlive it. The
        // system copies them.
        unsafe {
            let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                starts.len(),
                NonNull::new(starts.as_mut_ptr())?,
                NonNull::new(lengths.as_mut_ptr())?,
                length_size as i32,
                NonNull::from(&mut format),
            );
            owned(status, format)
        }
    }
}

struct H264 {
    length_size: usize,
    parameters: Parameters,
    /// Missing if the file only has the parameters in packets, until the first one came.
    session: Option<Session>,
    /// Pictures that others may still come before, in the order of their times.
    waiting: Vec<Frame>,
}

impl H264 {
    fn new(setup: &[u8]) -> Option<Self> {
        let (parameters, length_size) = Parameters::read(setup).ok()?;
        let session = if parameters.are_complete() {
            Some(Session::new(&parameters, length_size)?)
        } else {
            None
        };
        Some(Self {
            length_size,
            parameters,
            session,
            waiting: vec![],
        })
    }
}

impl Pictures for H264 {
    fn decode(&mut self, data: &[u8], time: Time) -> Result<Vec<Frame>, Broken> {
        let found = Parameters::find(data, self.length_size).map_err(|_| Broken)?;
        if found.are_complete() && found != self.parameters {
            self.session = Session::new(&found, self.length_size);
            self.parameters = found;
        }
        if data.is_empty() {
            return Ok(vec![]);
        }
        self.waiting
            .extend(self.session.as_ref().ok_or(Broken)?.decode(data, time)?);
        self.waiting.sort_by_key(|frame| frame.time);
        // The simplest profile has no pictures that are shown before those they're made from.
        const BASELINE: u8 = 66;
        let profile = self
            .parameters
            .sequence
            .first()
            .and_then(|unit| unit.get(1));
        let most = if profile == Some(&BASELINE) {
            0
        } else {
            REORDERED
        };
        let ready = self.waiting.len().saturating_sub(most);
        Ok(self.waiting.drain(..ready).collect())
    }

    fn finish(&mut self) -> Vec<Frame> {
        std::mem::take(&mut self.waiting)
    }

    fn reset(&mut self) {
        self.waiting.clear();
        if self.session.is_some() {
            self.session = Session::new(&self.parameters, self.length_size);
        }
    }
}

struct Session {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    output: Arc<Output>,
}

/// Where the system leaves its pictures, maybe from a thread of its own.
struct Output {
    crop: Crop,
    colors: Colors,
    frames: Mutex<Vec<Result<Frame, Broken>>>,
}

/// The part of a picture that is shown. The rest only fills up blocks of 16 pixels.
struct Crop {
    full_width: usize,
    full_height: usize,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
}

impl Session {
    fn new(parameters: &Parameters, length_size: usize) -> Option<Self> {
        let format = parameters.describe(length_size)?;
        // SAFETY: the format describes a video, as these calls need.
        let (size, shown) = unsafe {
            (
                CMVideoFormatDescriptionGetDimensions(&format),
                CMVideoFormatDescriptionGetCleanAperture(&format, true),
            )
        };
        if size.width <= 0
            || size.height <= 0
            || i64::from(size.width) * i64::from(size.height) > MOST_PIXELS
        {
            return None;
        }
        // Numbers that don't fit become the nearest that do, and `Output::copy` checks all of them.
        let crop = Crop {
            full_width: size.width as usize,
            full_height: size.height as usize,
            left: shown.origin.x as usize,
            top: shown.origin.y as usize,
            width: shown.size.width as usize,
            height: shown.size.height as usize,
        };
        // SAFETY: these are constants of the system, and values are only read as their own type.
        let (colors, is_full_range) = unsafe {
            let matrix = format.extension(kCMFormatDescriptionExtension_YCbCrMatrix);
            let matrix = matrix
                .as_deref()
                .and_then(|matrix| matrix.downcast_ref::<CFString>());
            let colors = match matrix {
                Some(matrix) if *matrix == *kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4 => {
                    Colors::Bt601
                }
                Some(matrix) if *matrix == *kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2 => {
                    Colors::Bt709
                }
                Some(matrix) if *matrix == *kCMFormatDescriptionYCbCrMatrix_ITU_R_2020 => {
                    Colors::Bt2020
                }
                _ => Colors::Unknown,
            };
            let range = format.extension(kCMFormatDescriptionExtension_FullRangeVideo);
            let range = range
                .as_deref()
                .and_then(|range| range.downcast_ref::<CFBoolean>());
            (colors, range.is_some_and(CFBoolean::as_bool))
        };
        let output = Arc::new(Output {
            crop,
            colors,
            frames: Mutex::default(),
        });

        // Asking for the range that the video has saves the system from converting it.
        let pixels = CFNumber::new_i32(if is_full_range {
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        } as i32);
        let callback = VTDecompressionOutputCallbackRecord {
            decompressionOutputCallback: Some(receive),
            decompressionOutputRefCon: Arc::as_ptr(&output).cast_mut().cast(),
        };
        let mut session = null_mut();
        // SAFETY: the dictionaries have the types that belong to these keys. `receive` gets a
        // pointer to `output`, which lives until `drop` has ended the session.
        let session = unsafe {
            let decoder = CFDictionary::<CFString, CFType>::from_slices(
                &[kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder],
                &[CFBoolean::new(false)],
            );
            let pictures = CFDictionary::<CFString, CFType>::from_slices(
                &[kCVPixelBufferPixelFormatTypeKey],
                &[&pixels],
            );
            let status = VTDecompressionSession::create(
                None,
                &format,
                Some(decoder.as_opaque()),
                Some(pictures.as_opaque()),
                &callback,
                NonNull::from(&mut session),
            );
            owned(status, session)?
        };
        Some(Self {
            session,
            format,
            output,
        })
    }

    /// Returns the picture of this packet, or none if the decoder left it out.
    fn decode(&self, data: &[u8], time: Time) -> Result<Vec<Frame>, Broken> {
        let sample = self.sample(data, time).ok_or(Broken)?;
        // SAFETY: the sample is complete. Without flags, the decoder gives the picture out before
        // the first call returns. The second one is there in case a decoder doesn't keep to that.
        let status = unsafe {
            let status = self.session.decode_frame(
                &sample,
                VTDecodeFrameFlags::empty(),
                null_mut(),
                null_mut(),
            );
            self.session.wait_for_asynchronous_frames();
            status
        };
        let frames = std::mem::take(&mut *self.output.frames());
        if status != 0 {
            return Err(Broken);
        }
        frames.into_iter().collect()
    }

    fn sample(&self, data: &[u8], time: Time) -> Option<CFRetained<CMSampleBuffer>> {
        let mut block = null_mut();
        let mut sample = null_mut();
        // SAFETY: the system allocates memory of this length itself, and `data` is copied into it.
        // The timing and the length outlive the call that reads them.
        unsafe {
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                null_mut(),
                data.len(),
                None,
                null(),
                0,
                data.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let block = owned(status, block)?;
            let start = NonNull::from(data).cast();
            if CMBlockBuffer::replace_data_bytes(start, &block, 0, data.len()) != 0 {
                return None;
            }
            let timing = CMSampleTimingInfo {
                duration: kCMTimeInvalid,
                presentationTimeStamp: CMTime::new(time, SECOND as i32),
                decodeTimeStamp: kCMTimeInvalid,
            };
            let status = CMSampleBuffer::create_ready(
                None,
                Some(&block),
                Some(&self.format),
                1,
                1,
                &timing,
                1,
                &data.len(),
                NonNull::from(&mut sample),
            );
            owned(status, sample)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: `decode` waits for all pictures, so none can arrive any more, and nothing uses
        // the session after this.
        unsafe { self.session.invalidate() };
    }
}

/// The system calls this for each picture.
unsafe extern "C-unwind" fn receive(
    output: *mut c_void,
    _: *mut c_void,
    status: i32,
    _: VTDecodeInfoFlags,
    picture: *mut CVImageBuffer,
    time: CMTime,
    _: CMTime,
) {
    // SAFETY: this is the pointer from `Session::new`, whose target outlives the session. The
    // picture is null or stays valid during this call.
    let (output, picture) = unsafe { (&*output.cast::<Output>(), picture.as_ref()) };
    let frame = match picture {
        _ if status != 0 => Err(Broken),
        Some(picture) => output.copy(picture, time.value).ok_or(Broken),
        None => return,
    };
    output.frames().push(frame);
}

impl Output {
    fn frames(&self) -> std::sync::MutexGuard<'_, Vec<Result<Frame, Broken>>> {
        self.frames.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn copy(&self, picture: &CVPixelBuffer, time: Time) -> Option<Frame> {
        // SAFETY: the picture is valid, and each successful call has its counterpart below.
        if unsafe { CVPixelBufferLockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly) } != 0 {
            return None;
        }
        let frame = self.copy_locked(picture, time);
        // SAFETY: it was locked above with the same flags, and nothing refers to its memory now.
        unsafe { CVPixelBufferUnlockBaseAddress(picture, CVPixelBufferLockFlags::ReadOnly) };
        frame
    }

    fn copy_locked(&self, picture: &CVPixelBuffer, time: Time) -> Option<Frame> {
        let pixels = CVPixelBufferGetPixelFormatType(picture);
        let is_full_range = pixels == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
        if !is_full_range && pixels != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            || CVPixelBufferGetPlaneCount(picture) != 2
        {
            return None;
        }
        let given = |plane| {
            let width = CVPixelBufferGetWidthOfPlane(picture, plane);
            (width, CVPixelBufferGetHeightOfPlane(picture, plane))
        };
        let crop = &self.crop;
        // The system can leave out the hidden part itself.
        let (left, top, width, height) = if given(0) == (crop.full_width, crop.full_height) {
            (crop.left, crop.top, crop.width, crop.height)
        } else {
            (0, 0, given(0).0, given(0).1)
        };
        if width == 0 || height == 0 {
            return None;
        }
        // Each row of a plane, where the second one has pairs of values for both colors.
        let rows = |plane, left: usize, top: usize, width: usize, height: usize| {
            let values = plane + 1;
            let (given_width, given_height) = given(plane);
            let stride = CVPixelBufferGetBytesPerRowOfPlane(picture, plane);
            let start = CVPixelBufferGetBaseAddressOfPlane(picture, plane).cast::<u8>();
            let fits = left.checked_add(width)? <= given_width
                && top.checked_add(height)? <= given_height
                && given_width.checked_mul(values)? <= stride;
            if start.is_null() || !fits {
                return None;
            }
            Some((top..top + height).map(move |row| {
                // SAFETY: the locked plane has `given_height` rows, `stride` bytes apart, and this
                // part was checked above to be inside of it.
                unsafe {
                    let start = start.add(row * stride + left * values);
                    std::slice::from_raw_parts(start, width * values)
                }
            }))
        };
        let (half_width, half_height) = (width.div_ceil(2), height.div_ceil(2));
        let mut planes = Vec::with_capacity(width * height + 2 * half_width * half_height);
        for row in rows(0, left, top, width, height)? {
            planes.extend_from_slice(row);
        }
        for color in 0..2 {
            for row in rows(1, left / 2, top / 2, half_width, half_height)? {
                planes.extend(row.iter().skip(color).step_by(2));
            }
        }
        Some(Frame {
            time,
            width: width as u32,
            height: height as u32,
            planes,
            colors: self.colors,
            is_full_range,
        })
    }
}

/// Samples of each channel that are asked for at once. Packets have 1024 or 2048.
const FRAMES: usize = 2048;

/// What `give_packet` returns if there is nothing more. It only has to differ from the errors of
/// the system.
const NO_MORE: i32 = i32::from_be_bytes(*b"more");

struct Aac {
    converter: AudioConverterRef,
    channels: usize,
    rate: u32,
}

/// All fields are zero, which means "not known" to the system.
const UNKNOWN_FORMAT: AudioStreamBasicDescription = AudioStreamBasicDescription {
    mSampleRate: 0.,
    mFormatID: 0,
    mFormatFlags: 0,
    mBytesPerPacket: 0,
    mFramesPerPacket: 0,
    mBytesPerFrame: 0,
    mChannelsPerFrame: 0,
    mBitsPerChannel: 0,
    mReserved: 0,
};

/// Puts the setup back into the lists that MPEG-4 files have around it, because the system wants
/// them. See `mp4::elementary_stream`, which takes them off.
fn with_lists(setup: &[u8]) -> Option<Vec<u8>> {
    // Every length has to fit into the last byte of its field.
    let length = u8::try_from(setup.len())
        .ok()
        .filter(|length| (2..=90).contains(length))?;
    let mut lists = vec![3, 0x80, 0x80, 0x80, 3 + 5 + 13 + 5 + length, 0, 0, 0];
    // MPEG-4 sound, without anything about the bit rate.
    lists.extend([4, 0x80, 0x80, 0x80, 13 + 5 + length, 0x40, 0x15]);
    lists.extend([0; 11]);
    lists.extend([5, 0x80, 0x80, 0x80, length]);
    lists.extend(setup);
    Some(lists)
}

/// The best way in which the system can play this. Files with HE-AAC also have a simpler one, with
/// half of the rate.
fn best_format(cookie: &[u8]) -> Option<AudioStreamBasicDescription> {
    const MOST_FORMATS: usize = 16;
    let info = AudioFormatInfo {
        mASBD: AudioStreamBasicDescription {
            mFormatID: kAudioFormatMPEG4AAC,
            ..UNKNOWN_FORMAT
        },
        mMagicCookie: NonNull::from(cookie).cast(),
        mMagicCookieSize: cookie.len() as u32,
    };
    let mut formats = [AudioFormatListItem {
        mASBD: UNKNOWN_FORMAT,
        mChannelLayoutTag: 0,
    }; MOST_FORMATS];
    let mut size = size_of_val(&formats) as u32;
    let mut best = 0_u32;
    let mut best_size = size_of::<u32>() as u32;
    // SAFETY: all sizes are those of what the pointers point to, and the system writes at most that
    // much. It sets `size` to what it wrote, so the second call reads only that.
    unsafe {
        if AudioFormatGetProperty(
            kAudioFormatProperty_FormatList,
            size_of_val(&info) as u32,
            (&raw const info).cast(),
            &mut size,
            formats.as_mut_ptr().cast(),
        ) != 0
            || size as usize > size_of_val(&formats)
            || AudioFormatGetProperty(
                kAudioFormatProperty_FirstPlayableFormatFromList,
                size,
                formats.as_ptr().cast(),
                &mut best_size,
                (&raw mut best).cast(),
            ) != 0
        {
            return None;
        }
    }
    let formats = &formats[..size as usize / size_of::<AudioFormatListItem>()];
    formats.get(best as usize).map(|format| format.mASBD)
}

impl Aac {
    fn new(setup: &[u8]) -> Option<Self> {
        let cookie = with_lists(setup)?;
        let format = best_format(&cookie)?;
        let shape = Samples {
            values: vec![],
            channels: format.mChannelsPerFrame as usize,
            rate: format.mSampleRate as u32,
        };
        if !shape.is_valid() {
            return None;
        }
        let bytes = format.mChannelsPerFrame * size_of::<f32>() as u32;
        let samples = AudioStreamBasicDescription {
            mSampleRate: format.mSampleRate,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: bytes,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytes,
            mChannelsPerFrame: format.mChannelsPerFrame,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let mut converter = null_mut();
        // SAFETY: both descriptions and the place for the result outlive the call.
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&format),
                NonNull::from(&samples),
                NonNull::from(&mut converter),
            )
        };
        if status != 0 || converter.is_null() {
            return None;
        }
        // From here on, it's disposed of if something fails.
        let this = Self {
            converter,
            channels: shape.channels,
            rate: shape.rate,
        };
        // SAFETY: the size is that of the cookie, which the system copies.
        let status = unsafe {
            AudioConverterSetProperty(
                converter,
                kAudioConverterDecompressionMagicCookie,
                cookie.len() as u32,
                NonNull::from(&cookie[..]).cast(),
            )
        };
        if status != 0 {
            return None;
        }
        this.sort_channels();
        Some(this)
    }

    /// AAC starts with the middle, but `sound::stereo` wants left and right first. If this fails,
    /// the sound only comes from the wrong sides.
    fn sort_channels(&self) {
        let order = match self.channels {
            3 => kAudioChannelLayoutTag_MPEG_3_0_A,
            5 => kAudioChannelLayoutTag_MPEG_5_0_A,
            6 => kAudioChannelLayoutTag_MPEG_5_1_A,
            8 => kAudioChannelLayoutTag_MPEG_7_1_A,
            _ => return,
        };
        let layout = AudioChannelLayout {
            mChannelLayoutTag: order,
            mChannelBitmap: AudioChannelBitmap(0),
            mNumberChannelDescriptions: 0,
            mChannelDescriptions: [AudioChannelDescription {
                mChannelLabel: 0,
                mChannelFlags: AudioChannelFlags(0),
                mCoordinates: [0.; 3],
            }],
        };
        // SAFETY: the size is that of the layout, which the system copies.
        unsafe {
            AudioConverterSetProperty(
                self.converter,
                kAudioConverterOutputChannelLayout,
                size_of_val(&layout) as u32,
                NonNull::from(&layout).cast(),
            );
        }
    }
}

/// The packet that `give_packet` hands over, once.
struct Packet<'a> {
    data: Option<&'a [u8]>,
    description: AudioStreamPacketDescription,
}

/// The system calls this when it needs data.
unsafe extern "C-unwind" fn give_packet(
    _: AudioConverterRef,
    count: NonNull<u32>,
    buffers: NonNull<AudioBufferList>,
    description: *mut *mut AudioStreamPacketDescription,
    packet: *mut c_void,
) -> i32 {
    // SAFETY: `Aac::decode` passes a pointer to its packet, which only this uses during the call.
    // The other pointers are valid as the system promises, and `description` can be null.
    unsafe {
        let packet = &mut *packet.cast::<Packet>();
        let Some(data) = packet.data.take() else {
            count.write(0);
            return NO_MORE;
        };
        count.write(1);
        let buffer = &mut (*buffers.as_ptr()).mBuffers[0];
        buffer.mDataByteSize = data.len() as u32;
        // The system only reads it.
        buffer.mData = data.as_ptr().cast_mut().cast();
        if !description.is_null() {
            description.write(&mut packet.description);
        }
    }
    0
}

impl Sound for Aac {
    fn decode(&mut self, data: &[u8]) -> Option<Samples> {
        let mut packet = Packet {
            data: (!data.is_empty()).then_some(data),
            description: AudioStreamPacketDescription {
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: u32::try_from(data.len()).ok()?,
            },
        };
        let mut values = vec![];
        loop {
            let start = values.len();
            values.resize(start + FRAMES * self.channels, 0_f32);
            let place = &mut values[start..];
            let mut buffers = AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: self.channels as u32,
                    mDataByteSize: size_of_val(place) as u32,
                    mData: place.as_mut_ptr().cast(),
                }],
            };
            let mut frames = FRAMES as u32;
            // SAFETY: the buffer has space for as many samples as this asks for. `data` and
            // `packet` live until the system has asked for more, or was reset below.
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    Some(give_packet),
                    (&raw mut packet).cast(),
                    NonNull::from(&mut frames),
                    NonNull::from(&mut buffers),
                    null_mut(),
                )
            };
            values.truncate(start + FRAMES.min(frames as usize) * self.channels);
            if status == NO_MORE {
                return Some(Samples {
                    values,
                    channels: self.channels,
                    rate: self.rate,
                });
            }
            if status != 0 || frames == 0 {
                self.reset();
                return None;
            }
        }
    }

    fn reset(&mut self) {
        // SAFETY: the converter is valid until `drop`.
        unsafe { AudioConverterReset(self.converter) };
    }
}

impl Drop for Aac {
    fn drop(&mut self) {
        // SAFETY: `AudioConverterNew` made it, and nothing uses it after this.
        unsafe { AudioConverterDispose(self.converter) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::{Demuxer, Event, Packet, Pieces};
    use crate::mp4::Mp4;

    /// 30 pictures of 320 by 180 with four areas: red, green, blue and a gray that gets lighter
    /// with each picture. Many are made from later ones, and the 16th is a key picture.
    const VIDEO: &[u8] = include_bytes!("../../tests/macos-video.mp4");
    const SOUND: &[u8] = include_bytes!("../../tests/macos-sound.mp4");

    fn read(file: &[u8]) -> (Track, Vec<Packet>) {
        let mut input = Pieces::default();
        input.push(file);
        input.is_complete = true;
        let mut mp4 = Mp4::new();
        let (mut track, mut packets) = (None, vec![]);
        loop {
            match mp4.next(&mut input).unwrap() {
                Event::Header(header) => track = header.tracks.first().cloned(),
                Event::Packet(packet) => packets.push(packet),
                Event::End => return (track.unwrap(), packets),
                _ => {}
            }
        }
    }

    fn decode(decoder: &mut dyn Pictures, packets: &[Packet]) -> Vec<Frame> {
        let decode = |packet: &Packet| decoder.decode(&packet.data, packet.time).unwrap();
        packets.iter().flat_map(decode).collect()
    }

    /// Brightness and both color values at a place.
    fn color(frame: &Frame, x: usize, y: usize) -> [u8; 3] {
        let (width, height) = (frame.width as usize, frame.height as usize);
        let half = width.div_ceil(2);
        let u = width * height + y / 2 * half + x / 2;
        let v = u + half * height.div_ceil(2);
        [
            frame.planes[y * width + x],
            frame.planes[u],
            frame.planes[v],
        ]
    }

    #[track_caller]
    fn assert_color(frame: &Frame, (x, y): (usize, usize), expected: [u8; 3]) {
        let found = color(frame, x, y);
        let is_near = found
            .iter()
            .zip(expected)
            .all(|(&found, value)| found.abs_diff(value) <= 4);
        assert!(
            is_near,
            "{found:?} instead of {expected:?} at {x}, {y} of {} ns",
            frame.time
        );
    }

    /// The frames have to be those of the video from `first` on.
    #[track_caller]
    fn assert_frames(frames: &[Frame], first: usize) {
        for (number, frame) in (first..).zip(frames) {
            assert_eq!(frame.time, number as Time * SECOND / 25);
            assert_eq!((frame.width, frame.height), (320, 180));
            assert_eq!(frame.planes.len(), 320 * 180 * 3 / 2);
            assert_eq!(frame.colors, Colors::Bt709);
            assert!(!frame.is_full_range);
            assert_color(frame, (80, 45), [63, 102, 240]);
            assert_color(frame, (240, 45), [173, 42, 26]);
            assert_color(frame, (80, 135), [32, 240, 118]);
            let gray = [16 + 7 * number as u8, 128, 128];
            assert_color(frame, (240, 135), gray);
            // The last row and column, right before the hidden part.
            assert_color(frame, (319, 179), gray);
        }
    }

    #[test]
    fn pictures_come_in_the_order_in_which_they_are_shown() {
        prepare();
        let (track, packets) = read(VIDEO);
        assert!(packets.windows(2).any(|pair| pair[1].time < pair[0].time));
        let mut decoder = pictures(&track).unwrap();
        let mut frames = decode(&mut *decoder, &packets);
        assert!(!frames.is_empty(), "nothing comes before the end");
        frames.extend(decoder.finish());
        assert_eq!(frames.len(), 30);
        assert_frames(&frames, 0);
    }

    #[test]
    fn a_reset_forgets_what_came_before() {
        let (track, packets) = read(VIDEO);
        let mut decoder = pictures(&track).unwrap();
        decode(&mut *decoder, &packets[..7]);
        decoder.reset();
        assert!(decoder.finish().is_empty());
        let key = packets.iter().rposition(|packet| packet.is_key).unwrap();
        let mut frames = decode(&mut *decoder, &packets[key..]);
        frames.extend(decoder.finish());
        assert_eq!(frames.len(), 15);
        assert_frames(&frames, 15);
    }

    #[test]
    fn parameters_can_be_in_the_packets() {
        let (mut track, mut packets) = read(VIDEO);
        let (parameters, length_size) = Parameters::read(&track.setup).unwrap();
        assert_eq!(length_size, 4);
        let mut start = vec![];
        for unit in parameters.sequence.iter().chain(&parameters.picture) {
            start.extend((unit.len() as u32).to_be_bytes());
            start.extend(unit);
        }
        packets[0].data.splice(..0, start);
        track.setup = vec![1, 100, 0, 13, 0xFF, 0xE0, 0];
        let mut decoder = pictures(&track).unwrap();
        assert!(decoder.decode(&packets[1].data, 0).is_err());
        let mut frames = decode(&mut *decoder, &packets);
        frames.extend(decoder.finish());
        assert_eq!(frames.len(), 30);
        assert_frames(&frames, 0);
    }

    #[test]
    fn simple_pictures_do_not_wait_and_keep_their_range() {
        let (track, packets) = read(include_bytes!("../../tests/macos-full.mp4"));
        let mut decoder = pictures(&track).unwrap();
        for packet in &packets {
            let frames = decoder.decode(&packet.data, packet.time).unwrap();
            assert_eq!(frames.len(), 1);
            let frame = &frames[0];
            assert_eq!(
                (frame.time, frame.width, frame.height),
                (packet.time, 64, 36)
            );
            assert_eq!(frame.colors, Colors::Bt601);
            assert!(frame.is_full_range);
            assert_color(frame, (16, 18), [250, 128, 128]);
            assert_color(frame, (48, 35), [40, 90, 200]);
        }
    }

    /// Calls `check` with copies in which something is wrong: cut off, or with other bytes.
    fn with_mistakes(data: &[u8], mut check: impl FnMut(&[u8])) {
        for length in 0..data.len().min(64) {
            check(&data[..length]);
        }
        for at in 0..data.len().min(200) {
            for change in [0x01, 0x80, 0xFF] {
                let mut data = data.to_vec();
                data[at] ^= change;
                check(&data);
            }
        }
    }

    /// These only have to survive. What comes out doesn't matter.
    #[test]
    fn broken_data_does_no_harm() {
        let (track, packets) = read(VIDEO);
        let with_setup = |setup: &[u8]| Track {
            setup: setup.to_vec(),
            ..track.clone()
        };
        with_mistakes(&track.setup, |setup| {
            if let Some(mut decoder) = pictures(&with_setup(setup)) {
                let _ = decoder.decode(&packets[0].data, 0);
                decoder.finish();
            }
        });
        let mut decoder = pictures(&track).unwrap();
        with_mistakes(&packets[0].data, |data| drop(decoder.decode(data, 0)));
        with_mistakes(&packets[1].data, |data| drop(decoder.decode(data, 0)));
        // A length that goes beyond the end.
        assert!(decoder.decode(&[0xFF, 0xFF, 0xFF, 0xFF, 0x65], 0).is_err());

        let (track, packets) = read(SOUND);
        let with_setup = |setup: &[u8]| Track {
            setup: setup.to_vec(),
            ..track.clone()
        };
        with_mistakes(&track.setup, |setup| {
            if let Some(mut decoder) = sound(&with_setup(setup)) {
                let samples = decoder.decode(&packets[4].data);
                assert!(samples.is_none_or(|samples| samples.is_valid()));
            }
        });
        let mut decoder = sound(&track).unwrap();
        with_mistakes(&packets[4].data, |data| drop(decoder.decode(data)));
        // Afterwards, it still works.
        decoder.reset();
        assert!(
            packets
                .iter()
                .all(|packet| decoder.decode(&packet.data).is_some())
        );
    }

    fn hear(track: &Track, packets: &[Packet]) -> Samples {
        let mut decoder = sound(track).unwrap();
        let mut all = Samples::default();
        for packet in packets {
            let samples = decoder.decode(&packet.data).unwrap();
            (all.channels, all.rate) = (samples.channels, samples.rate);
            all.values.extend(samples.values);
        }
        all
    }

    /// Which of these tones is the loudest in a channel, without the start and the end.
    fn loudest(samples: &Samples, channel: usize, tones: &[u32]) -> u32 {
        let values = samples
            .values
            .iter()
            .skip(channel)
            .step_by(samples.channels);
        let length = samples.values.len() / samples.channels;
        let values: Vec<f32> = values.copied().take(length - 1024).skip(3072).collect();
        let loudness = |tone: u32| {
            let step = std::f32::consts::TAU * tone as f32 / samples.rate as f32;
            let (mut a, mut b) = (0., 0.);
            for (at, value) in values.iter().enumerate() {
                let (sin, cos) = (at as f32 * step).sin_cos();
                a += value * sin;
                b += value * cos;
            }
            a * a + b * b
        };
        let loudest = tones
            .iter()
            .copied()
            .max_by(|&a, &b| loudness(a).total_cmp(&loudness(b)));
        loudest.unwrap()
    }

    #[test]
    fn stereo_sound_has_its_tones() {
        prepare();
        let (track, packets) = read(SOUND);
        let samples = hear(&track, &packets);
        assert_eq!((samples.channels, samples.rate), (2, 44_100));
        // The decoder may keep the last packets.
        let length = samples.values.len() / 2 / 1024;
        assert!(
            (packets.len() - 2..=packets.len()).contains(&length),
            "{length} packets"
        );
        let tones = [220, 440, 660, 880, 1760];
        assert_eq!(
            [0, 1].map(|channel| loudest(&samples, channel, &tones)),
            [440, 880]
        );
        let loudness = samples
            .values
            .iter()
            .fold(0_f32, |most, value| most.max(value.abs()));
        assert!((0.3..0.9).contains(&loudness), "{loudness}");
    }

    #[test]
    fn surround_sound_starts_with_left_and_right() {
        let (track, packets) = read(include_bytes!("../../tests/macos-surround.mp4"));
        let samples = hear(&track, &packets);
        assert_eq!((samples.channels, samples.rate), (6, 48_000));
        let tones = [500, 700, 900, 60, 1100, 1300];
        let found: Vec<_> = (0..6)
            .map(|channel| loudest(&samples, channel, &tones))
            .collect();
        assert_eq!(found, tones);
    }

    /// The setup says that this is HE-AAC. The packets lack the part for high tones, which the
    /// decoder leaves empty then, but it has to use the full rate.
    #[test]
    fn he_aac_doubles_the_rate() {
        let (mut track, packets) = read(include_bytes!("../../tests/macos-half.mp4"));
        // The second kind of AAC, with 22050 and then 44100 samples in a second, in stereo.
        track.setup = vec![0x2B, 0x92, 0x08];
        let samples = hear(&track, &packets);
        assert_eq!((samples.channels, samples.rate), (2, 44_100));
        let length = samples.values.len() / 2 / 2048;
        assert!(
            (packets.len() - 2..=packets.len()).contains(&length),
            "{length} packets"
        );
        assert_eq!(loudest(&samples, 0, &[220, 440, 880]), 440);
    }
}
