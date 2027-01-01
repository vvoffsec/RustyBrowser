//! The window for printing of Windows.

use std::ptr::null;
use std::{mem, thread};

use windows_sys::Win32::Foundation::{GlobalFree, HWND};
use windows_sys::Win32::Globalization::{GetLocaleInfoEx, LOCALE_IPAPERSIZE, LOCALE_RETURN_NUMBER};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteDC, GetDeviceCaps, HALFTONE, HDC,
    LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT, PHYSICALOFFSETX, PHYSICALOFFSETY, PHYSICALWIDTH,
    SRCCOPY, SetStretchBltMode, StretchDIBits,
};
use windows_sys::Win32::Storage::Xps::{AbortDoc, DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::UI::Controls::Dialogs::{
    PD_ALLPAGES, PD_NOCURRENTPAGE, PD_NOSELECTION, PD_PAGENUMS, PD_RESULT_PRINT, PD_RETURNDC,
    PD_USEDEVMODECOPIESANDCOLLATE, PRINTDLGEXW, PRINTPAGERANGE, PrintDlgExW, START_PAGE_GENERAL,
};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use super::{DENSITY, Document, POINTS, Paper, Sheet, Writing};

/// How many parts such as "1-3, 7" the person can choose.
const MOST_RANGES: usize = 16;

pub fn default_paper() -> Paper {
    let mut paper = 0u32;
    let wanted = LOCALE_IPAPERSIZE | LOCALE_RETURN_NUMBER;
    // SAFETY: without a name, it's about the person's own settings. A number takes the room of two
    // letters.
    unsafe { GetLocaleInfoEx(null(), wanted, (&raw mut paper).cast(), 2) };
    // 5 is Legal, which such countries use for contracts.
    if matches!(paper, 1 | 5) {
        Paper::LETTER
    } else {
        Paper::A4
    }
}

/// Shows the window for printing. Calls `tell` with what the person should know, if there is something.
pub fn print(window: &Window, document: Document, tell: impl FnOnce(String) + Send + 'static) {
    let handle = window.window_handle().map(|handle| handle.as_raw());
    let Ok(RawWindowHandle::Win32(handle)) = handle else {
        return;
    };
    let owner = handle.hwnd.get();
    // The call only returns when the window is closed.
    thread::spawn(move || {
        // SAFETY: this thread does nothing else, and gives back what it has asked for.
        let is_done = unsafe {
            let has_com = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0;
            let is_done = ask_and_print(owner as HWND, &document);
            if has_com {
                CoUninitialize();
            }
            is_done
        };
        if !is_done {
            tell("The page couldn't be printed.".into());
        }
    });
}

/// Returns false after an error. It isn't one if the person didn't want to print.
///
/// # Safety
/// The thread has to be ready for COM.
unsafe fn ask_and_print(owner: HWND, document: &Document) -> bool {
    let count = document.sheets.len() as u32;
    let mut ranges = [PRINTPAGERANGE {
        nFromPage: 1,
        nToPage: count,
    }; MOST_RANGES];
    // SAFETY: the parts that aren't set may be zero.
    let mut dialog: PRINTDLGEXW = unsafe { mem::zeroed() };
    dialog.lStructSize = size_of::<PRINTDLGEXW>() as u32;
    dialog.hwndOwner = owner;
    dialog.Flags = PD_ALLPAGES
        | PD_NOCURRENTPAGE
        | PD_NOSELECTION
        | PD_RETURNDC
        | PD_USEDEVMODECOPIESANDCOLLATE;
    dialog.nMaxPageRanges = MOST_RANGES as u32;
    dialog.lpPageRanges = ranges.as_mut_ptr();
    dialog.nMinPage = 1;
    dialog.nMaxPage = count;
    dialog.nCopies = 1;
    dialog.nStartPage = START_PAGE_GENERAL;
    // SAFETY: `ranges` lives longer than the window. What it returns is given back below.
    unsafe {
        let is_shown = PrintDlgExW(&raw mut dialog) >= 0;
        let mut is_done = is_shown;
        if is_shown && dialog.dwResultAction == PD_RESULT_PRINT {
            let ranges = &ranges[..ranges.len().min(dialog.nPageRanges as usize)];
            let is_chosen = |number| {
                dialog.Flags & PD_PAGENUMS == 0
                    || (ranges.iter()).any(|it| (it.nFromPage..=it.nToPage).contains(&number))
            };
            let sheets = (1..).zip(&document.sheets);
            let sheets = sheets.filter(|(number, _)| is_chosen(*number));
            let _writing = Writing::begin();
            is_done = print_sheets(dialog.hDC, document, sheets.map(|(_, sheet)| sheet));
        }
        if !dialog.hDC.is_null() {
            DeleteDC(dialog.hDC);
        }
        for memory in [dialog.hDevMode, dialog.hDevNames] {
            if !memory.is_null() {
                GlobalFree(memory);
            }
        }
        is_done
    }
}

/// # Safety
/// `printer` has to be open.
unsafe fn print_sheets<'a>(
    printer: HDC,
    document: &Document,
    sheets: impl Iterator<Item = &'a Sheet>,
) -> bool {
    let title: Vec<u16> = document.title.encode_utf16().chain([0]).collect();
    let info = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: title.as_ptr(),
        lpszOutput: null(),
        lpszDatatype: null(),
        fwType: 0,
    };
    // SAFETY: the printer is open, and `title` ends with a zero.
    unsafe {
        if StartDocW(printer, &raw const info) <= 0 {
            // The person closed the window that asks for the name of a file, or there was an error,
            // which Windows shows itself.
            return true;
        }
        SetStretchBltMode(printer, HALFTONE);
        for sheet in sheets {
            let is_done =
                StartPage(printer) > 0 && draw(printer, document, sheet) && EndPage(printer) > 0;
            if !is_done {
                AbortDoc(printer);
                return false;
            }
        }
        EndDoc(printer) > 0
    }
}

/// # Safety
/// `printer` has to be open.
unsafe fn draw(printer: HDC, document: &Document, sheet: &Sheet) -> bool {
    // SAFETY: the printer is open.
    let about = |what| unsafe { GetDeviceCaps(printer, what as i32) } as f32;
    // The printer's own dots for each point.
    let (across, down) = (about(LOGPIXELSX) / POINTS, about(LOGPIXELSY) / POINTS);
    let paper = &document.paper;
    let (width, height) = (paper.width * across, paper.height * down);
    // The person may have chosen smaller paper.
    let fit = (about(PHYSICALWIDTH) / width)
        .min(about(PHYSICALHEIGHT) / height)
        .min(1.0);
    // Printers count from the first dot that they can reach.
    let left = (about(PHYSICALWIDTH) - width * fit) / 2.0 + document.margin * across * fit;
    let top = (about(PHYSICALHEIGHT) - height * fit) / 2.0 + document.margin * down * fit;
    let size = |dots: usize, scale: f32| (dots as f32 * POINTS / DENSITY * scale * fit) as i32;

    let picture = from_bottom(sheet);
    // SAFETY: the parts that aren't set may be zero.
    let mut info: BITMAPINFO = unsafe { mem::zeroed() };
    info.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: sheet.width as i32,
        biHeight: sheet.height as i32,
        biPlanes: 1,
        biBitCount: 24,
        biCompression: BI_RGB,
        ..info.bmiHeader
    };
    // SAFETY: `picture` has all rows that `info` tells of.
    let rows = unsafe {
        StretchDIBits(
            printer,
            (left - about(PHYSICALOFFSETX)) as i32,
            (top - about(PHYSICALOFFSETY)) as i32,
            size(sheet.width, across),
            size(sheet.height, down),
            0,
            0,
            sheet.width as i32,
            sheet.height as i32,
            picture.as_ptr().cast(),
            &raw const info,
            DIB_RGB_COLORS,
            SRCCOPY,
        )
    };
    rows > 0
}

/// Windows wants the last row first, blue before green and red, and rows of whole groups of four
/// bytes.
fn from_bottom(sheet: &Sheet) -> Vec<u8> {
    let dots = sheet.dots();
    let row = sheet.width * 3;
    let mut picture = Vec::with_capacity(row.next_multiple_of(4) * sheet.height);
    for row in dots.chunks_exact(row.max(1)).rev() {
        for dot in row.as_chunks::<3>().0 {
            let [red, green, blue] = *dot;
            picture.extend([blue, green, red]);
        }
        picture.resize(picture.len().next_multiple_of(4), 0);
    }
    picture
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_begin_with_the_last_row() {
        let sheet = crate::printing::pack(1, &[1, 2, 3, 255, 4, 5, 6, 255], Vec::new());
        assert_eq!(from_bottom(&sheet), [6, 5, 4, 0, 3, 2, 1, 0]);
    }
}
