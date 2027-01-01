//! Cameras through Video4Linux, which is a part of the kernel.

use std::ffi::{c_int, c_ulong, c_void};
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Result};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::ptr::null_mut;
use std::slice::from_raw_parts;

use yuv::{YuvPackedImage, YuvRange, YuvStandardMatrix};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use super::{LONGEST_SIDE, MOMENT, Picture, Trouble, is_possible};
use crate::microphone::Failure;

/// How many cameras are looked at. One often has several files.
const MOST_FILES: u32 = 64;
/// The kernel fills one of them while the others are read.
const BUFFERS: u32 = 4;

const CAPTURE: u32 = 1;
const MAPPED: u32 = 1;
const ANY_FIELD: u32 = 0;
const CAN_CAPTURE: u32 = 0x1;
const CAN_STREAM: u32 = 0x0400_0000;
const PLAIN: u32 = u32::from_le_bytes(*b"YUYV");
const JPEG: u32 = u32::from_le_bytes(*b"MJPG");

// These are as in `linux/videodev2.h` on computers with 64 bits.

#[repr(C)]
#[derive(Default)]
struct Abilities {
    names: [[u8; 16]; 5],
    version: u32,
    all: u32,
    of_this_file: u32,
    reserved: [u32; 3],
}

#[repr(C, align(8))]
struct Format {
    kind: u32,
    _gap: u32,
    width: u32,
    height: u32,
    pixels: u32,
    field: u32,
    row_bytes: u32,
    bytes: u32,
    rest: [u32; 44],
}

#[repr(C)]
#[derive(Default)]
struct Request {
    count: u32,
    kind: u32,
    memory: u32,
    rest: [u32; 2],
}

#[repr(C)]
#[derive(Default)]
struct Buffer {
    index: u32,
    kind: u32,
    used: u32,
    flags: u32,
    field: u32,
    _gap: u32,
    time: [u64; 2],
    code: [u32; 4],
    sequence: u32,
    memory: u32,
    offset: u64,
    length: u32,
    rest: [u32; 3],
}

/// One that takes a pointer to a `T`. Its size is a part of the whole number.
struct Call<T> {
    number: u8,
    /// 1 if the kernel reads it, 2 if it writes it.
    direction: u32,
    _type: std::marker::PhantomData<T>,
}

impl<T> Call<T> {
    const fn new(number: u8, direction: u32) -> Self {
        let _type = std::marker::PhantomData;
        Self {
            number,
            direction,
            _type,
        }
    }

    fn run(&self, file: &File, value: &mut T) -> Result<()> {
        let size = size_of::<T>() as u32;
        let number =
            self.direction << 30 | size << 16 | u32::from(b'V') << 8 | u32::from(self.number);
        loop {
            // SAFETY: the calls below fit their types, and the value lives until this returns.
            let result = unsafe {
                libc::ioctl(
                    file.as_raw_fd(),
                    c_ulong::from(number) as _,
                    std::ptr::from_mut(value),
                )
            };
            if result != -1 {
                return Ok(());
            }
            let error = Error::last_os_error();
            if error.kind() != ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

const GET_ABILITIES: Call<Abilities> = Call::new(0, 2);
const SET_FORMAT: Call<Format> = Call::new(5, 3);
const REQUEST: Call<Request> = Call::new(8, 3);
const ABOUT_BUFFER: Call<Buffer> = Call::new(9, 3);
const GIVE: Call<Buffer> = Call::new(15, 3);
const TAKE: Call<Buffer> = Call::new(17, 3);
const START: Call<u32> = Call::new(18, 1);

const _: () = {
    assert!(size_of::<Abilities>() == 104);
    assert!(size_of::<Format>() == 208);
    assert!(size_of::<Request>() == 20);
    assert!(size_of::<Buffer>() == 88);
};

struct Mapped {
    start: *const u8,
    length: usize,
}

// SAFETY: it's only memory, which belongs to whoever has this.
unsafe impl Send for Mapped {}

impl Mapped {
    fn new(file: &File, length: usize, offset: u64) -> Result<Self> {
        // SAFETY: this asks for new memory, and the kernel checks the rest.
        let start = unsafe {
            libc::mmap(
                null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                offset as _,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        Ok(Self {
            start: start.cast(),
            length,
        })
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: this is what `mmap` gave, and nobody has it any more.
        unsafe { libc::munmap(self.start.cast_mut().cast::<c_void>(), self.length) };
    }
}

/// Closing the file turns the camera off.
pub struct Camera {
    buffers: Vec<Mapped>,
    file: File,
    format: Format,
}

impl Camera {
    pub fn open(size: (u32, u32)) -> std::result::Result<Self, Failure> {
        let mut failure = Failure::Missing;
        for number in 0..MOST_FILES {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(format!("/dev/video{number}"));
            match file.and_then(|file| Self::start(file, size)) {
                Ok(Some(camera)) => return Ok(camera),
                // Not a camera.
                Ok(None) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    log::warn!("The camera {number} can't be used: {error}");
                    failure = Failure::Busy;
                }
            }
        }
        Err(failure)
    }

    fn start(file: File, size: (u32, u32)) -> Result<Option<Self>> {
        let mut abilities = Abilities::default();
        GET_ABILITIES.run(&file, &mut abilities)?;
        let needed = CAN_CAPTURE | CAN_STREAM;
        if abilities.of_this_file & needed != needed {
            return Ok(None);
        }
        let Some(format) = choose_format(&file, size)? else {
            return Ok(None);
        };
        let mut request = Request {
            count: BUFFERS,
            kind: CAPTURE,
            memory: MAPPED,
            ..Request::default()
        };
        REQUEST.run(&file, &mut request)?;
        let mut buffers = vec![];
        for index in 0..request.count {
            let mut buffer = Buffer::at(index);
            ABOUT_BUFFER.run(&file, &mut buffer)?;
            let length = buffer.length as usize;
            buffers.push(Mapped::new(&file, length, buffer.offset & 0xffff_ffff)?);
            GIVE.run(&file, &mut Buffer::at(index))?;
        }
        START.run(&file, &mut { CAPTURE })?;
        Ok(Some(Self {
            buffers,
            file,
            format,
        }))
    }

    pub fn next(&mut self) -> std::result::Result<Picture, Trouble> {
        let over = |error: Error| Trouble::Over(error.to_string());
        let mut wait = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: this is one of them, and lives until the call returns.
        match unsafe { libc::poll(&mut wait, 1, MOMENT.as_millis() as c_int) } {
            0 => return Err(Trouble::Broken),
            -1 if Error::last_os_error().kind() != ErrorKind::Interrupted => {
                return Err(over(Error::last_os_error()));
            }
            _ => {}
        }
        let mut buffer = Buffer::at(0);
        match TAKE.run(&self.file, &mut buffer) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Err(Trouble::Broken),
            Err(error) => return Err(over(error)),
        }
        let index = buffer.index;
        let picture = self.buffers.get(index as usize).and_then(|mapped| {
            let length = mapped.length.min(buffer.used as usize);
            // SAFETY: that much is mapped, and the kernel doesn't write there until it gets the
            // buffer back.
            let data = unsafe { from_raw_parts(mapped.start, length) };
            self.format.picture(data)
        });
        GIVE.run(&self.file, &mut Buffer::at(index)).map_err(over)?;
        picture.ok_or(Trouble::Broken)
    }
}

impl Buffer {
    fn at(index: u32) -> Self {
        Self {
            index,
            kind: CAPTURE,
            memory: MAPPED,
            ..Self::default()
        }
    }
}

/// The camera takes what comes closest to the size. Most of them can only send large pictures fast
/// enough as JPEG.
fn choose_format(file: &File, (width, height): (u32, u32)) -> Result<Option<Format>> {
    let kinds = if width * height > 640 * 480 {
        [JPEG, PLAIN]
    } else {
        [PLAIN, JPEG]
    };
    for pixels in kinds {
        let mut format = Format {
            kind: CAPTURE,
            _gap: 0,
            width,
            height,
            pixels,
            field: ANY_FIELD,
            row_bytes: 0,
            bytes: 0,
            rest: [0; 44],
        };
        match SET_FORMAT.run(file, &mut format) {
            Ok(()) if format.pixels == pixels && is_possible((format.width, format.height)) => {
                return Ok(Some(format));
            }
            // It has chosen something else.
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::InvalidInput => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

impl Format {
    fn picture(&self, data: &[u8]) -> Option<Picture> {
        if self.pixels == JPEG {
            // The picture can have another size than the camera said.
            let options = DecoderOptions::default()
                .jpeg_set_out_colorspace(ColorSpace::BGRA)
                .set_max_width(LONGEST_SIDE as usize)
                .set_max_height(LONGEST_SIDE as usize);
            let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), options);
            let pixels = decoder.decode().ok()?;
            let info = decoder.info()?;
            return Some(Picture {
                width: info.width.into(),
                height: info.height.into(),
                pixels,
            });
        }
        let image = YuvPackedImage {
            yuy: data,
            yuy_stride: self.row_bytes,
            width: self.width,
            height: self.height,
        };
        let mut pixels = vec![0; self.width as usize * self.height as usize * 4];
        let (range, matrix) = (YuvRange::Limited, YuvStandardMatrix::Bt601);
        yuv::yuyv422_to_bgra(&image, &mut pixels, self.width * 4, range, matrix).ok()?;
        Some(Picture {
            width: self.width,
            height: self.height,
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_picture_gets_its_colors() {
        let format = Format {
            kind: CAPTURE,
            _gap: 0,
            width: 2,
            height: 2,
            pixels: PLAIN,
            field: ANY_FIELD,
            // Four more than needed.
            row_bytes: 8,
            bytes: 16,
            rest: [0; 44],
        };
        let (red, blue) = ([81, 90, 81, 240], [41, 240, 41, 110]);
        let data = [red, [0; 4], blue, [0; 4]].concat();
        let picture = format.picture(&data).unwrap();
        let (pixels, _) = picture.pixels.as_chunks::<4>();
        let is_like = |at: usize, wanted: [u8; 4]| {
            let mut parts = pixels[at].iter().zip(wanted);
            parts.all(|(is, wanted)| is.abs_diff(wanted) < 3)
        };
        assert!(is_like(1, [0, 0, 255, 255]), "{pixels:?}");
        assert!(is_like(2, [255, 0, 0, 255]), "{pixels:?}");
        // The camera has sent less than it said.
        assert!(format.picture(&data[..8]).is_none());
    }
}
