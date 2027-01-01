//! Cameras through Media Foundation.

use std::ptr::{null_mut, slice_from_raw_parts_mut};
use std::slice::from_raw_parts;
use std::sync::LazyLock;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};

use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaEvent, IMFMediaSource,
    IMFMediaType, IMFSample, IMFSourceReader, IMFSourceReaderCallback,
    IMFSourceReaderCallback_Impl, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ASYNC_CALLBACK,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MFMediaType_Video, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{Error, HRESULT, Interface, Ref, Result, implement, s, w};

use super::{MOMENT, Picture, Trouble, is_possible};
use crate::microphone::Failure;
use crate::system::windows::{Com, MEDIA_FOUNDATION, function, library};

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// More than a camera has.
const MOST_TYPES: u32 = 1000;
/// Many cameras can't send their largest pictures any faster than a few times per second.
const LEAST_RATE: f64 = 20.;

struct Functions {
    create_attributes: unsafe extern "system" fn(*mut Option<IMFAttributes>, u32) -> HRESULT,
    find: unsafe extern "system" fn(
        Option<&IMFAttributes>,
        *mut *mut Option<IMFActivate>,
        *mut u32,
    ) -> HRESULT,
    create_reader: unsafe extern "system" fn(
        Option<&IMFMediaSource>,
        Option<&IMFAttributes>,
        *mut Option<IMFSourceReader>,
    ) -> HRESULT,
}

/// Some editions of Windows come without them.
static FUNCTIONS: LazyLock<Option<Functions>> = LazyLock::new(|| {
    // SAFETY: the types are those in mfapi.h, mfidl.h and mfreadwrite.h, where the pointers are to an
    // interface or null.
    unsafe {
        Some(Functions {
            create_attributes: function(library(w!("mfplat.dll"))?, s!("MFCreateAttributes"))?,
            find: function(library(w!("mf.dll"))?, s!("MFEnumDeviceSources"))?,
            create_reader: function(
                library(w!("mfreadwrite.dll"))?,
                s!("MFCreateSourceReaderFromMediaSource"),
            )?,
        })
    }
});

impl Functions {
    fn attributes(&self) -> Result<IMFAttributes> {
        let mut attributes = None;
        // SAFETY: the pointer is to a local variable, which can hold the new interface.
        unsafe { (self.create_attributes)(&mut attributes, 1).ok()? };
        attributes.ok_or_else(Error::empty)
    }

    /// The first one that the system names.
    fn first_camera(&self) -> Result<Option<IMFActivate>> {
        let wanted = self.attributes()?;
        let (mut list, mut count) = (null_mut(), 0);
        // SAFETY: the pointers are to local variables. The list is ours then, has this length, and is
        // freed after all that was in it.
        unsafe {
            wanted.SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )?;
            (self.find)(Some(&wanted), &mut list, &mut count).ok()?;
            if list.is_null() {
                return Ok(None);
            }
            let all = &mut *slice_from_raw_parts_mut(list, count as usize);
            let mut first = None;
            for camera in all.iter_mut().map(Option::take) {
                first = first.or(camera);
            }
            CoTaskMemFree(Some(list.cast_const().cast()));
            Ok(first)
        }
    }

    fn reader(
        &self,
        source: &IMFMediaSource,
        size: (u32, u32),
        reads: SyncSender<Read>,
    ) -> Result<IMFSourceReader> {
        let media_foundation = MEDIA_FOUNDATION.as_ref().ok_or_else(Error::empty)?;
        let options = self.attributes()?;
        let callback = IMFSourceReaderCallback::from(Callback(reads));
        let mut reader = None;
        // SAFETY: the pointers are to local variables. The callback keeps what it needs itself.
        unsafe {
            options.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)?;
            options.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            (self.create_reader)(Some(source), Some(&options), &mut reader).ok()?;
            let reader = reader.ok_or_else(Error::empty)?;
            if let Some(own) = closest_type(&reader, size) {
                reader.SetCurrentMediaType(STREAM, None, &own)?;
                let wanted = media_foundation.media_type().ok_or_else(Error::empty)?;
                wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                wanted.SetUINT64(&MF_MT_FRAME_SIZE, own.GetUINT64(&MF_MT_FRAME_SIZE)?)?;
                reader.SetCurrentMediaType(STREAM, None, &wanted)?;
            }
            Ok(reader)
        }
    }
}

/// Two numbers are often in one, such as the width and the height.
fn halves(both: u64) -> (u32, u32) {
    ((both >> 32) as u32, both as u32)
}

fn closest_type(reader: &IMFSourceReader, (width, height): (u32, u32)) -> Option<IMFMediaType> {
    // SAFETY: these only read.
    let types =
        (0..MOST_TYPES).map_while(|index| unsafe { reader.GetNativeMediaType(STREAM, index) }.ok());
    types.min_by_key(|it| {
        // SAFETY: see above.
        let (size, rate) = unsafe {
            (
                it.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0),
                it.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0),
            )
        };
        let (size, rate) = (halves(size), halves(rate));
        let is_slow = f64::from(rate.0) < LEAST_RATE * f64::from(rate.1.max(1));
        let distance = u64::from(size.0.abs_diff(width)) + u64::from(size.1.abs_diff(height));
        (is_slow, distance)
    })
}

/// What the system has read: how that went, what `MF_SOURCE_READER_FLAG` says, and the picture.
struct Read(HRESULT, u32, Option<IMFSample>);

// SAFETY: the system hands it out on threads of its own, and its samples can go to any other.
unsafe impl Send for Read {}

/// Reading could wait for a broken camera without an end, so the system calls this instead.
#[implement(IMFSourceReaderCallback)]
struct Callback(SyncSender<Read>);

impl IMFSourceReaderCallback_Impl for Callback_Impl {
    fn OnReadSample(
        &self,
        status: HRESULT,
        _: u32,
        flags: u32,
        _: i64,
        sample: Ref<IMFSample>,
    ) -> Result<()> {
        // There's place, because only one is asked for at once.
        let _ = self.0.try_send(Read(status, flags, sample.cloned()));
        Ok(())
    }

    fn OnFlush(&self, _: u32) -> Result<()> {
        Ok(())
    }

    fn OnEvent(&self, _: u32, _: Ref<IMFMediaEvent>) -> Result<()> {
        Ok(())
    }
}

/// It stays on the thread that opened it.
pub struct Camera {
    reader: IMFSourceReader,
    reads: Receiver<Read>,
    /// Whether the next picture was asked for.
    is_reading: bool,
    source: IMFMediaSource,
    /// Has to go last.
    _com: Com,
}

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: nothing is read from it any more. This turns it off.
        let _ = unsafe { self.source.Shutdown() };
    }
}

impl Camera {
    pub fn open(size: (u32, u32)) -> std::result::Result<Self, Failure> {
        let com = Com::new().ok_or(Failure::Busy)?;
        // The first one also starts Media Foundation.
        let functions = (MEDIA_FOUNDATION.as_ref())
            .and(FUNCTIONS.as_ref())
            .ok_or(Failure::Missing)?;
        let busy = |error: Error| {
            log::warn!("The camera can't be used: {error}");
            Failure::Busy
        };
        let first = functions.first_camera().map_err(busy)?;
        let first = first.ok_or(Failure::Missing)?;
        // SAFETY: it was just found.
        let source: IMFMediaSource = unsafe { first.ActivateObject() }.map_err(busy)?;
        let (sender, reads) = mpsc::sync_channel(1);
        let reader = match functions.reader(&source, size, sender) {
            Ok(reader) => reader,
            Err(error) => {
                // SAFETY: nobody else has it.
                let _ = unsafe { source.Shutdown() };
                return Err(busy(error));
            }
        };
        Ok(Self {
            reader,
            reads,
            is_reading: false,
            source,
            _com: com,
        })
    }

    pub fn next(&mut self) -> std::result::Result<Picture, Trouble> {
        let over = |error: Error| Trouble::Over(error.to_string());
        if !self.is_reading {
            // SAFETY: with a callback, there are no places for the results.
            let read = unsafe { (self.reader).ReadSample(STREAM, 0, None, None, None, None) };
            read.map_err(over)?;
            self.is_reading = true;
        }
        let Read(status, flags, sample) =
            (self.reads.recv_timeout(MOMENT)).map_err(|error| match error {
                RecvTimeoutError::Timeout => Trouble::Broken,
                RecvTimeoutError::Disconnected => Trouble::Over(error.to_string()),
            })?;
        self.is_reading = false;
        status.ok().map_err(over)?;
        if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0 {
            return Err(Trouble::Over("nothing more comes".to_owned()));
        }
        // There's none if only the format has changed, which is looked up for each picture.
        let sample = sample.ok_or(Trouble::Broken)?;
        // SAFETY: it stays on this thread.
        let (buffer, kind) = unsafe {
            (
                sample.ConvertToContiguousBuffer().map_err(over)?,
                self.reader.GetCurrentMediaType(STREAM).map_err(over)?,
            )
        };
        picture(&buffer, &kind).ok_or(Trouble::Broken)
    }
}

fn picture(buffer: &IMFMediaBuffer, kind: &IMFMediaType) -> Option<Picture> {
    // SAFETY: this only reads.
    let (width, height) = halves(unsafe { kind.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?);
    if !is_possible((width, height)) {
        return None;
    }
    let row = width as usize * 4;
    let mut pixels = Vec::with_capacity(row * height as usize);
    // SAFETY: what is locked belongs to us until it's unlocked. `Lock2D` says where the upper row is
    // and how far it is to the next one, which may be a step back, and all rows are there. `Lock` says
    // how long the memory is.
    unsafe {
        if let Ok(rows) = buffer.cast::<IMF2DBuffer>() {
            let (mut start, mut step) = (null_mut(), 0);
            rows.Lock2D(&mut start, &mut step).ok()?;
            if step.unsigned_abs() as usize >= row {
                for index in 0..height as isize {
                    let start = start.offset(index * step as isize);
                    pixels.extend_from_slice(from_raw_parts(start, row));
                }
            }
            let _ = rows.Unlock2D();
        } else {
            let (mut start, mut length) = (null_mut(), 0);
            buffer.Lock(&mut start, None, Some(&mut length)).ok()?;
            let data = from_raw_parts(start, length as usize);
            let step = kind.GetUINT32(&MF_MT_DEFAULT_STRIDE);
            let step = step.map_or(row as i32, |step| step as i32);
            let rows = data.chunks_exact((step.unsigned_abs() as usize).max(row));
            let rows = rows.take(height as usize).map(|whole| &whole[..row]);
            // A step back means that the lowest row comes first.
            if step < 0 {
                rows.rev().for_each(|row| pixels.extend_from_slice(row));
            } else {
                rows.for_each(|row| pixels.extend_from_slice(row));
            }
            let _ = buffer.Unlock();
        }
    }
    // The fourth byte has no meaning there.
    pixels
        .as_chunks_mut()
        .0
        .iter_mut()
        .for_each(|[.., alpha]: &mut [u8; 4]| *alpha = 255);
    (pixels.len() == row * height as usize && !pixels.is_empty()).then_some(Picture {
        width,
        height,
        pixels,
    })
}
