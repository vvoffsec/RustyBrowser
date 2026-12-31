//! The print sheet of macOS, on the browser's window.

use objc2::{AnyThread, MainThreadMarker};
use objc2_app_kit::{NSPrintInfo, NSView};
use objc2_foundation::{NSCopying, NSData, NSSize, NSString};
use objc2_pdf_kit::{PDFDocument, PDFPrintScalingMode};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use super::{Document, Paper};

/// The one that the person has chosen for all programs.
pub fn default_paper() -> Paper {
    let size = NSPrintInfo::sharedPrintInfo().paperSize();
    let (width, height) = (size.width as f32, size.height as f32);
    if width < 100.0 || height < 100.0 {
        return Paper::A4;
    }
    Paper {
        width: width.min(height),
        height: width.max(height),
    }
}

/// Shows the sheet for printing. Calls `tell` with what the person should know, if there is something.
pub fn print(window: &Window, mut document: Document, tell: impl FnOnce(String) + Send + 'static) {
    if show(window, &mut document).is_none() {
        tell("The page couldn't be printed.".into());
    }
}

fn show(window: &Window, document: &mut Document) -> Option<()> {
    let main_thread = MainThreadMarker::new()?;
    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    // SAFETY: winit's window has this view for as long as it lives.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    let window = view.window()?;

    let data = NSData::with_bytes(&document.pdf());
    // SAFETY: it only reads the data.
    let pdf = unsafe { PDFDocument::initWithData(PDFDocument::alloc(), &data) }?;
    let info = NSPrintInfo::sharedPrintInfo().copy();
    let Paper { width, height } = document.paper;
    info.setPaperSize(NSSize::new(width.into(), height.into()));
    let mode = PDFPrintScalingMode::PageScaleDownToFit;
    // SAFETY: this is the main thread.
    let operation = unsafe {
        pdf.printOperationForPrintInfo_scalingMode_autoRotate(Some(&info), mode, true, main_thread)
    }?;
    operation.setJobTitle(Some(&NSString::from_str(&document.title)));
    // SAFETY: nobody wants to hear when it's over.
    unsafe {
        operation.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
            &window,
            None,
            None,
            std::ptr::null_mut(),
        );
    }
    Some(())
}
