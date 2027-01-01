//! Cameras through AVFoundation.

use std::slice::from_raw_parts;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceInput,
    AVCaptureOutput, AVCaptureSession, AVCaptureSessionPreset640x480,
    AVCaptureSessionPreset1280x720, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSBundle, NSDictionary, NSNumber, NSString, ns_string};

use super::{MOMENT, Picture, Trouble, is_possible};
use crate::microphone::Failure;

/// Whether the person lets this program use the microphone. The system asks them the first time, and
/// this waits for that.
pub fn may_hear() -> bool {
    // SAFETY: the system sets it before the program starts.
    is_allowed(
        unsafe { AVMediaTypeAudio },
        ns_string!("NSMicrophoneUsageDescription"),
    )
}

/// The same for the camera.
pub(super) fn may_see() -> Result<(), Failure> {
    device()?;
    // SAFETY: the system sets it before the program starts.
    let kind = unsafe { AVMediaTypeVideo };
    is_allowed(kind, ns_string!("NSCameraUsageDescription"))
        .then_some(())
        .ok_or(Failure::Busy)
}

fn device() -> Result<Retained<AVCaptureDevice>, Failure> {
    // SAFETY: the system sets it before the program starts.
    let kind = unsafe { AVMediaTypeVideo }.ok_or(Failure::Missing)?;
    // SAFETY: this is the kind for video.
    unsafe { AVCaptureDevice::defaultDeviceWithMediaType(kind) }.ok_or(Failure::Missing)
}

/// `reason` is where the program says why. Without one, the system would end the whole browser.
fn is_allowed(kind: Option<&AVMediaType>, reason: &NSString) -> bool {
    let Some(kind) = kind else {
        return false;
    };
    let about = NSBundle::mainBundle();
    if about.objectForInfoDictionaryKey(reason).is_none() {
        log::warn!("This program doesn't say why it needs the camera or the microphone");
        return false;
    }
    // SAFETY: both only take the kinds for sound and video, and this is one of them.
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(kind) } {
        AVAuthorizationStatus::Authorized => true,
        AVAuthorizationStatus::NotDetermined => {
            let (sender, answer) = mpsc::channel();
            let tell = RcBlock::new(move |is_allowed: Bool| {
                let _ = sender.send(is_allowed.as_bool());
            });
            // SAFETY: see above. The system keeps the block for as long as it needs it.
            unsafe {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(kind, &tell);
            }
            answer.recv().unwrap_or(false)
        }
        _ => false,
    }
}

define_class!(
    // SAFETY: `NSObject` asks nothing of its subclasses, and this has no `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = SyncSender<Picture>]
    struct Eye;

    unsafe impl NSObjectProtocol for Eye {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Eye {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn see(&self, _: &AVCaptureOutput, sample: &CMSampleBuffer, _: &AVCaptureConnection) {
            // SAFETY: the sample is there during this call.
            let image = unsafe { sample.image_buffer() };
            if let Some(picture) = image.and_then(|image| picture(&image)) {
                // Who hasn't taken the last one misses this one.
                let _ = self.ivars().try_send(picture);
            }
        }
    }
);

impl Eye {
    fn new(pictures: SyncSender<Picture>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(pictures);
        // SAFETY: this is how an `NSObject` begins.
        unsafe { msg_send![super(this), init] }
    }
}

fn picture(image: &CVPixelBuffer) -> Option<Picture> {
    let flags = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: it's locked while it's read, and has this many rows of this length.
    unsafe {
        if CVPixelBufferLockBaseAddress(image, flags) != 0 {
            return None;
        }
        let (width, height) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
        let step = CVPixelBufferGetBytesPerRow(image);
        let start = CVPixelBufferGetBaseAddress(image).cast::<u8>().cast_const();
        let mut pixels = vec![];
        let is_there =
            !start.is_null() && is_possible((width as u32, height as u32)) && step >= width * 4;
        if is_there {
            pixels.reserve(width * height * 4);
            for row in 0..height {
                pixels.extend_from_slice(from_raw_parts(start.add(row * step), width * 4));
            }
        }
        CVPixelBufferUnlockBaseAddress(image, flags);
        (is_there && !pixels.is_empty()).then_some(Picture {
            width: width as u32,
            height: height as u32,
            pixels,
        })
    }
}

pub struct Camera {
    session: Retained<AVCaptureSession>,
    output: Retained<AVCaptureVideoDataOutput>,
    /// The output doesn't keep it.
    _eye: Retained<Eye>,
    _queue: DispatchRetained<DispatchQueue>,
    pictures: Receiver<Picture>,
}

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: the session was set up completely. Nothing comes after this.
        unsafe {
            self.session.stopRunning();
            self.output.setSampleBufferDelegate_queue(None, None);
        }
    }
}

impl Camera {
    pub fn open((width, height): (u32, u32)) -> Result<Self, Failure> {
        let device = device()?;
        let (sender, pictures) = mpsc::sync_channel(1);
        let eye = Eye::new(sender);
        let queue = DispatchQueue::new("Camera", None);
        // SAFETY: each thing is only added if the session says that it can be, the queue does one thing
        // after the other, and the settings have the type that belongs to this key.
        unsafe {
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device);
            let input = input.map_err(|error| {
                log::warn!("The camera can't be used: {error}");
                Failure::Busy
            })?;
            let session = AVCaptureSession::new();
            let output = AVCaptureVideoDataOutput::new();
            if !session.canAddInput(&input) || !session.canAddOutput(&output) {
                return Err(Failure::Busy);
            }
            session.beginConfiguration();
            session.addInput(&input);
            session.addOutput(&output);
            let size = if width * height > 640 * 480 {
                AVCaptureSessionPreset1280x720
            } else {
                AVCaptureSessionPreset640x480
            };
            if session.canSetSessionPreset(size) {
                session.setSessionPreset(size);
            }
            // Both names stand for the same type.
            let key = &*std::ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast::<NSString>();
            let format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
            let format: Retained<AnyObject> = format.into();
            output.setVideoSettings(Some(&NSDictionary::from_retained_objects(
                &[key],
                &[format],
            )));
            let delegate = ProtocolObject::from_ref(&*eye);
            output.setSampleBufferDelegate_queue(Some(delegate), Some(&queue));
            session.commitConfiguration();
            session.startRunning();
            Ok(Self {
                session,
                output,
                _eye: eye,
                _queue: queue,
                pictures,
            })
        }
    }

    pub(super) fn next(&mut self) -> Result<Picture, Trouble> {
        self.pictures
            .recv_timeout(MOMENT)
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => Trouble::Broken,
                RecvTimeoutError::Disconnected => Trouble::Over(error.to_string()),
            })
    }
}
