//! Turns the packets of a video into pictures.

use std::ptr::NonNull;

use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_MC_BT470BG, DAV1D_MC_BT601, DAV1D_MC_BT709, DAV1D_PIXEL_LAYOUT_I400,
    DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture,
    dav1d_open, dav1d_picture_unref, dav1d_send_data,
};
use vp8_encoder::scale_i420;
use yuv::{
    BufferStoreMut, YuvConversionMode, YuvPlanarImage, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix,
};

use crate::decoders::Remote;
use crate::demux::{Codec, Packet, Time, Track};
use crate::live::Frame;
use crate::system::Colors;

/// In pixels: 8K. Each picture that waits to be shown takes four bytes for each of them.
const MOST_PIXELS: u32 = 7680 * 4320;

/// A picture as it's drawn, with the bytes in the order blue, green, red and alpha.
#[derive(Clone)]
pub struct Picture {
    pub time: Time,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// How many pixels share one value for their color.
#[derive(Clone, Copy)]
enum Sharing {
    Quarter,
    Half,
    None,
}

/// The planes of a decoded picture, with one byte for each value.
struct Planes<'a> {
    width: u32,
    height: u32,
    /// Brightness and the two for color, each with the length of its rows.
    planes: [(&'a [u8], usize); 3],
    sharing: Sharing,
    colors: Colors,
    is_full_range: bool,
}

impl Planes<'_> {
    fn draw(&self, time: Time) -> Option<Picture> {
        let (width, height) = (self.width, self.height);
        if width == 0 || height == 0 || width.checked_mul(height)? > MOST_PIXELS {
            return None;
        }
        let [
            (y_plane, y_stride),
            (u_plane, u_stride),
            (v_plane, v_stride),
        ] = self.planes;
        let image = YuvPlanarImage {
            y_plane,
            y_stride: y_stride as u32,
            u_plane,
            u_stride: u_stride as u32,
            v_plane,
            v_stride: v_stride as u32,
            width,
            height,
        };
        let range = if self.is_full_range {
            YuvRange::Full
        } else {
            YuvRange::Limited
        };
        let matrix = match self.colors {
            Colors::Unknown if height < 720 => YuvStandardMatrix::Bt601,
            Colors::Bt601 => YuvStandardMatrix::Bt601,
            Colors::Unknown | Colors::Bt709 => YuvStandardMatrix::Bt709,
            Colors::Bt2020 => YuvStandardMatrix::Bt2020,
        };
        let row = width * 4;
        let mut pixels = vec![0; row as usize * height as usize];
        let convert = match self.sharing {
            Sharing::Quarter => yuv::yuv420_to_bgra,
            Sharing::Half => yuv::yuv422_to_bgra,
            Sharing::None => yuv::yuv444_to_bgra,
        };
        convert(&image, &mut pixels, row, range, matrix).ok()?;
        Some(Picture {
            time,
            width,
            height,
            pixels,
        })
    }
}

/// Draws a picture whose planes follow each other without gaps, as in [`crate::system::Frame`].
pub fn draw_quarter(
    time: Time,
    (width, height): (u32, u32),
    planes: &[u8],
    colors: Colors,
    is_full_range: bool,
) -> Option<Picture> {
    let half = width.div_ceil(2) as usize;
    let color_size = half * height.div_ceil(2) as usize;
    let (y, rest) = planes.split_at_checked(width as usize * height as usize)?;
    let (u, v) = rest.split_at_checked(color_size)?;
    let planes = Planes {
        width,
        height,
        planes: [(y, width as usize), (u, half), (v, half)],
        sharing: Sharing::Quarter,
        colors,
        is_full_range,
    };
    planes.draw(time)
}

/// Leaves only the upper eight bits of values with more of them, in the byte order of files.
fn shorten(plane: &[u8], bits: u32) -> Vec<u8> {
    let shift = bits.clamp(8, 16) - 8;
    let value = |pair: &[u8; 2]| (u16::from_le_bytes(*pair) >> shift).min(255) as u8;
    plane.as_chunks().0.iter().map(value).collect()
}

/// A picture in the form that encoders want, with its planes one after the other.
pub struct PlanarFrame {
    width: u32,
    height: u32,
    planes: Vec<u8>,
}

impl PlanarFrame {
    pub fn new(frame: &Frame) -> Option<Self> {
        let (width, height) = (frame.width, frame.height);
        let half = width.div_ceil(2);
        let y_size = (width * height) as usize;
        let uv_size = (half * height.div_ceil(2)) as usize;
        let mut planes = vec![0; y_size + 2 * uv_size];
        let (y, rest) = planes.split_at_mut(y_size);
        let (u, v) = rest.split_at_mut(uv_size);
        let mut image = YuvPlanarImageMut {
            y_plane: BufferStoreMut::Borrowed(y),
            y_stride: width,
            u_plane: BufferStoreMut::Borrowed(u),
            u_stride: half,
            v_plane: BufferStoreMut::Borrowed(v),
            v_stride: half,
            width,
            height,
        };
        let (range, matrix) = (YuvRange::Limited, YuvStandardMatrix::Bt601);
        let mode = YuvConversionMode::Balanced;
        yuv::bgra_to_yuv420(&mut image, &frame.pixels, width * 4, range, matrix, mode).ok()?;
        Some(Self {
            width,
            height,
            planes,
        })
    }

    pub fn scale(&self, (width, height): (u32, u32)) -> Self {
        let mut planes = vec![];
        scale_i420(&self.picture(), width, height, &mut planes);
        Self {
            width,
            height,
            planes,
        }
    }

    pub fn picture(&self) -> vp8_decoder::Picture<'_> {
        let half = self.width.div_ceil(2) as usize;
        let (y, rest) = (self.planes).split_at(self.width as usize * self.height as usize);
        let (u, v) = rest.split_at(half * self.height.div_ceil(2) as usize);
        vp8_decoder::Picture {
            width: self.width,
            height: self.height,
            y,
            u,
            v,
            y_stride: self.width as usize,
            uv_stride: half,
        }
    }
}

#[derive(Debug)]
pub struct Broken;

pub trait Decoder: Send {
    /// Gives a packet to the decoder. The pictures that are ready then go to `show`, which says
    /// for a time whether it needs that picture, and takes it.
    fn decode(&mut self, packet: &Packet, show: &mut dyn Show) -> Result<(), Broken>;

    /// Gives out the pictures that are left at the end.
    fn finish(&mut self, _show: &mut dyn Show) {}

    /// Forgets everything, because another part of the video follows.
    fn reset(&mut self);

    /// Whether nothing can be decoded any more.
    fn is_gone(&self) -> bool {
        false
    }
}

pub trait Show {
    /// Drawing takes time, so pictures that nobody will see are left out.
    fn wants(&mut self, time: Time) -> bool;
    fn show(&mut self, picture: Picture);
}

pub fn decoder(track: &Track) -> Option<Box<dyn Decoder>> {
    Some(match track.codec {
        Codec::Vp8 => Box::new(Vp8::default()),
        Codec::Vp9 => Box::new(Vp9::new()),
        Codec::Av1 => Box::new(Av1::new(&track.setup)?),
        Codec::H264 => Box::new(Remote::open(track)?),
        _ => return None,
    })
}

pub struct Vp8(vp8_decoder::Decoder);

impl Default for Vp8 {
    fn default() -> Self {
        let mut decoder = vp8_decoder::Decoder::new();
        decoder.set_max_pixels(MOST_PIXELS.into());
        Self(decoder)
    }
}

impl Vp8 {
    fn planes(&mut self, data: &[u8]) -> Result<Option<Planes<'_>>, Broken> {
        let picture = self.0.decode(data).map_err(|_| Broken)?;
        Ok(picture.map(|picture| Planes {
            width: picture.width,
            height: picture.height,
            planes: [
                (picture.y, picture.y_stride),
                (picture.u, picture.uv_stride),
                (picture.v, picture.uv_stride),
            ],
            sharing: Sharing::Quarter,
            colors: Colors::Bt601,
            is_full_range: false,
        }))
    }

    pub fn picture(&mut self, data: &[u8]) -> Result<Option<Picture>, Broken> {
        let planes = self.planes(data)?;
        let draw = |planes: Planes<'_>| planes.draw(Time::default()).ok_or(Broken);
        planes.map(draw).transpose()
    }
}

impl Decoder for Vp8 {
    fn decode(&mut self, packet: &Packet, show: &mut dyn Show) -> Result<(), Broken> {
        if let Some(planes) = self.planes(&packet.data)?
            && show.wants(packet.time)
        {
            show.show(planes.draw(packet.time).ok_or(Broken)?);
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.0.reset();
    }
}

struct Vp9 {
    decoder: rusty_vp9::Vp9Decoder,
    colors: Colors,
    is_full_range: bool,
}

impl Vp9 {
    fn new() -> Self {
        Self {
            decoder: rusty_vp9::Vp9Decoder::new(),
            colors: Colors::Unknown,
            is_full_range: false,
        }
    }

    /// The decoder doesn't pass on what the start of a key picture says about colors and size.
    fn look_at_start(&mut self, data: &[u8]) -> Result<(), Broken> {
        let mut bits = Bits { data, position: 0 };
        let mut read = |count| bits.read(count).ok_or(Broken);
        let marker = read(2)?;
        let profile = read(1)? | read(1)? << 1;
        if profile == 3 {
            read(1)?;
        }
        let (shows_existing, is_inter, _) = (read(1)?, read(1)?, read(2)?);
        if marker != 2 || shows_existing == 1 || is_inter == 1 {
            return Ok(());
        }
        read(24)?;
        if profile >= 2 {
            read(1)?;
        }
        const RGB: u32 = 7;
        let colors = read(3)?;
        self.colors = match colors {
            1 | 3 | 4 => Colors::Bt601,
            2 => Colors::Bt709,
            5 => Colors::Bt2020,
            RGB => return Err(Broken),
            _ => Colors::Unknown,
        };
        self.is_full_range = read(1)? == 1;
        if profile == 1 || profile == 3 {
            read(3)?;
        }
        let (width, height) = (read(16)? + 1, read(16)? + 1);
        if width
            .checked_mul(height)
            .is_none_or(|pixels| pixels > MOST_PIXELS)
        {
            return Err(Broken);
        }
        Ok(())
    }

    fn show(&mut self, packet: &Packet, show: &mut dyn Show) -> Result<(), Broken> {
        loop {
            let frame = match self.decoder.next_frame() {
                Ok(frame) => frame,
                Err(rusty_vp9::Error::Again | rusty_vp9::Error::Eof) => return Ok(()),
                Err(_) => return Err(Broken),
            };
            if !show.wants(packet.time) {
                continue;
            }
            let [y, u, v] = &frame.planes[..] else {
                return Err(Broken);
            };
            let [y_stride, u_stride, v_stride] = frame.strides[..] else {
                return Err(Broken);
            };
            let short;
            let planes = if frame.bit_depth > 8 {
                short = [y, u, v].map(|plane| shorten(plane, frame.bit_depth));
                let [y, u, v] = &short;
                [
                    (&y[..], y_stride / 2),
                    (&u[..], u_stride / 2),
                    (&v[..], v_stride / 2),
                ]
            } else {
                [(&y[..], y_stride), (&u[..], u_stride), (&v[..], v_stride)]
            };
            let planes = Planes {
                width: frame.width,
                height: frame.height,
                planes,
                sharing: match (frame.subsampling_x, frame.subsampling_y) {
                    (1, 1) => Sharing::Quarter,
                    (1, 0) => Sharing::Half,
                    (0, 0) => Sharing::None,
                    _ => return Err(Broken),
                },
                colors: self.colors,
                is_full_range: self.is_full_range,
            };
            show.show(planes.draw(packet.time).ok_or(Broken)?);
        }
    }
}

impl Decoder for Vp9 {
    fn decode(&mut self, packet: &Packet, show: &mut dyn Show) -> Result<(), Broken> {
        if packet.data.is_empty() {
            return Ok(());
        }
        self.look_at_start(&packet.data)?;
        self.decoder.push(&packet.data, None).map_err(|_| Broken)?;
        self.show(packet, show)
    }

    fn reset(&mut self) {
        *self = Self::new();
    }
}

pub struct Bits<'a> {
    pub data: &'a [u8],
    pub position: usize,
}

impl Bits<'_> {
    pub fn read(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.position / 8)?;
            value = (value << 1) | u32::from(byte >> (7 - self.position % 8) & 1);
            self.position += 1;
        }
        Some(value)
    }
}

struct Av1 {
    context: Option<Dav1dContext>,
    /// What comes before the first packet.
    setup: Vec<u8>,
    is_new: bool,
    /// After something broken, nothing can be decoded until the next key.
    needs_key: bool,
}

// SAFETY: the decoder may be used from any thread, as long as only one uses it at a time, and here
// that needs `&mut self`.
unsafe impl Send for Av1 {}

/// "Try again", as the C library that this is a port of returns it.
#[cfg(not(target_os = "macos"))]
const AGAIN: i32 = -11;
#[cfg(target_os = "macos")]
const AGAIN: i32 = -35;

impl Av1 {
    fn new(setup: &[u8]) -> Option<Self> {
        Some(Self {
            context: Some(Self::open()?),
            setup: setup.get(4..).unwrap_or(&[]).to_vec(),
            is_new: true,
            needs_key: false,
        })
    }

    fn open() -> Option<Dav1dContext> {
        let mut settings = std::mem::MaybeUninit::<Dav1dSettings>::uninit();
        let mut context = None;
        // SAFETY: the first call fills the settings in. Both pointers are valid for these calls.
        let result = unsafe {
            dav1d_default_settings(NonNull::from(&mut settings).cast());
            let mut settings = settings.assume_init();
            // At least two, to work on two pictures at the same time.
            settings.n_threads = std::thread::available_parallelism()
                .map_or(2, |count| count.get().clamp(2, MOST_THREADS))
                as i32;
            // Each picture more that is worked on at the same time takes memory and time to start.
            settings.max_frame_delay = 2;
            settings.frame_size_limit = MOST_PIXELS;
            settings.all_layers = 0;
            settings.logger = std::mem::zeroed();
            dav1d_open(
                Some(NonNull::from(&mut context)),
                Some(NonNull::from(&mut settings)),
            )
        };
        if result.0 == 0 { context } else { None }
    }

    fn close(&mut self) {
        if self.context.is_some() {
            // SAFETY: `dav1d_open` made this, and afterwards it's `None`.
            unsafe { dav1d_close(Some(NonNull::from(&mut self.context))) }
        }
    }

    fn send(&mut self, bytes: &[u8], time: Time, show: &mut dyn Show) -> Result<(), Broken> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut data = Dav1dData::default();
        // SAFETY: the decoder makes a buffer of this length, which is only used if that worked.
        unsafe {
            let buffer = dav1d_data_create(Some(NonNull::from(&mut data)), bytes.len());
            if buffer.is_null() {
                return Err(Broken);
            }
            buffer.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        }
        data.m.timestamp = time;
        let mut result = Ok(());
        while data.sz > 0 {
            // SAFETY: the context is open, and the data was made above.
            let sent = unsafe { dav1d_send_data(self.context, Some(NonNull::from(&mut data))) }.0;
            let shown = self.show(show);
            if sent != 0 && sent != AGAIN || shown.is_err() {
                result = Err(Broken);
                break;
            }
        }
        // SAFETY: the data was made above. It's empty if the decoder took it.
        unsafe { dav1d_data_unref(Some(NonNull::from(&mut data))) };
        result
    }

    fn show(&mut self, show: &mut dyn Show) -> Result<(), Broken> {
        loop {
            let mut picture = Dav1dPicture::default();
            // SAFETY: the context is open, and the picture is valid and empty.
            match unsafe { dav1d_get_picture(self.context, Some(NonNull::from(&mut picture))) }.0 {
                0 => {}
                AGAIN => return Ok(()),
                _ => return Err(Broken),
            }
            let time = picture.m.timestamp;
            let drawn = show.wants(time).then(|| draw_av1(&picture, time));
            // SAFETY: the picture came from the decoder, and nothing refers to it any more.
            unsafe { dav1d_picture_unref(Some(NonNull::from(&mut picture))) };
            if let Some(drawn) = drawn {
                show.show(drawn.ok_or(Broken)?);
            }
        }
    }
}

/// More threads than this hardly make it faster.
const MOST_THREADS: usize = 8;

fn draw_av1(picture: &Dav1dPicture, time: Time) -> Option<Picture> {
    let (width, height) = (
        usize::try_from(picture.p.w).ok()?,
        usize::try_from(picture.p.h).ok()?,
    );
    let bits = u32::try_from(picture.p.bpc).ok()?;
    let sharing = match picture.p.layout {
        DAV1D_PIXEL_LAYOUT_I400 | DAV1D_PIXEL_LAYOUT_I420 => Sharing::Quarter,
        DAV1D_PIXEL_LAYOUT_I422 => Sharing::Half,
        _ => Sharing::None,
    };
    let color_width = if matches!(sharing, Sharing::None) {
        width
    } else {
        width.div_ceil(2)
    };
    let color_height = if matches!(sharing, Sharing::Quarter) {
        height.div_ceil(2)
    } else {
        height
    };
    let bytes = if bits > 8 { 2 } else { 1 };
    let plane = |index: usize, width: usize, height: usize| {
        let Some(start) = picture.data[index] else {
            // A picture without colors.
            return vec![128; width * height];
        };
        let stride = picture.stride[index.min(1)];
        let mut plane = Vec::with_capacity(width * height * bytes);
        for row in 0..height {
            // SAFETY: the decoder gives out planes with this many rows of this width, and `stride`
            // bytes between the starts of two rows.
            plane.extend_from_slice(unsafe {
                let start = start.as_ptr().cast::<u8>().offset(row as isize * stride);
                std::slice::from_raw_parts(start, width * bytes)
            });
        }
        if bits > 8 {
            shorten(&plane, bits)
        } else {
            plane
        }
    };
    let y = plane(0, width, height);
    let u = plane(1, color_width, color_height);
    let v = plane(2, color_width, color_height);
    // SAFETY: pictures from the decoder always come with the header that they belong to.
    let header = unsafe { picture.seq_hdr?.as_ref() };
    // Colors that aren't divided this way are only used for pictures without loss.
    const RGB: u32 = 0;
    let colors = match header.mtrx {
        RGB => return None,
        DAV1D_MC_BT709 => Colors::Bt709,
        DAV1D_MC_BT470BG | DAV1D_MC_BT601 => Colors::Bt601,
        9 | 10 => Colors::Bt2020,
        _ => Colors::Unknown,
    };
    let planes = Planes {
        width: width as u32,
        height: height as u32,
        planes: [(&y, width), (&u, color_width), (&v, color_width)],
        sharing,
        colors,
        is_full_range: header.color_range != 0,
    };
    planes.draw(time)
}

impl Av1 {
    fn send_packet(&mut self, packet: &Packet, show: &mut dyn Show) -> Result<(), Broken> {
        if std::mem::take(&mut self.is_new) {
            // Packets usually repeat this, so an error doesn't matter.
            let setup = std::mem::take(&mut self.setup);
            let _ = self.send(&setup, packet.time, show);
            self.setup = setup;
        }
        let result = self.send(&packet.data, packet.time, show);
        if result.is_err() {
            // Start afresh, without what is left of the broken picture.
            self.reset();
        }
        result
    }
}

impl Decoder for Av1 {
    fn decode(&mut self, packet: &Packet, show: &mut dyn Show) -> Result<(), Broken> {
        if self.needs_key && !packet.is_key {
            return Err(Broken);
        }
        let mut result = self.send_packet(packet, show);
        if result.is_err() && packet.is_key {
            // Maybe only the picture before was broken.
            result = self.send_packet(packet, show);
        }
        self.needs_key = result.is_err();
        result
    }

    fn finish(&mut self, show: &mut dyn Show) {
        // Each call gives out one more picture that was still worked on.
        for _ in 0..8 {
            let _ = self.show(show);
        }
    }

    fn reset(&mut self) {
        self.close();
        self.context = Self::open();
        self.is_new = true;
    }
}

impl Drop for Av1 {
    fn drop(&mut self) {
        self.close();
    }
}
