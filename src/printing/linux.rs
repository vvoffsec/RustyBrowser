//! The desktop's own window for printing, through xdg-desktop-portal.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::FromRawFd;
use std::{env, thread};

use futures_util::StreamExt;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;
use zbus::{Connection, Fd, OwnedVariant, Proxy, Variant};

use super::{Document, Paper, Writing};
use crate::downloads;

const PORTAL: &str = "org.freedesktop.portal.Desktop";

/// The countries that use other paper than A4.
const LETTER: [&str; 14] = [
    "BZ", "CA", "CL", "CO", "CR", "GT", "MX", "NI", "PA", "PH", "PR", "SV", "US", "VE",
];

pub fn default_paper() -> Paper {
    let names = ["LC_ALL", "LC_PAPER", "LANG"].into_iter();
    let name = names.filter_map(|name| env::var(name).ok());
    paper_for(&{ name }.find(|name| !name.is_empty()).unwrap_or_default())
}

/// For a name such as `en_US.UTF-8`.
fn paper_for(locale: &str) -> Paper {
    let country = locale.split('_').nth(1).and_then(|rest| rest.get(..2));
    if country.is_some_and(|country| LETTER.contains(&country)) {
        Paper::LETTER
    } else {
        Paper::A4
    }
}

/// Shows the window for printing. Calls `tell` with what the person should know, if there is
/// something.
pub fn print(window: &Window, mut document: Document, tell: impl FnOnce(String) + Send + 'static) {
    let handle = window.window_handle().map(|handle| handle.as_raw());
    let parent = match handle {
        Ok(RawWindowHandle::Xlib(handle)) => format!("x11:{:x}", handle.window),
        Ok(RawWindowHandle::Xcb(handle)) => format!("x11:{:x}", handle.window),
        // On Wayland, only the window itself could say more.
        _ => String::new(),
    };
    let mut writing = Some(Writing::begin());
    thread::spawn(move || {
        let pdf = document.pdf();
        let asked = zbus::block_on(ask(&parent, &document.title, &pdf, &mut writing));
        if asked.is_ok_and(|is_done| is_done) {
            return;
        }
        writing.get_or_insert_with(Writing::begin);
        // A desktop without such a window still has programs that can print a PDF.
        tell(match downloads::keep(&document.title, "pdf", &pdf) {
            Ok(name) => format!(
                "This desktop has no window for printing. “{name}” is in your Downloads folder."
            ),
            Err(reason) => format!("The page couldn't be printed: {reason}."),
        });
    });
}

/// Returns false if there was no window. It's not an error if the person didn't want to print. The browser
/// can close while the window is open.
async fn ask(
    parent: &str,
    title: &str,
    pdf: &[u8],
    writing: &mut Option<Writing>,
) -> zbus::Result<bool> {
    let bus = Connection::session().await?;
    let name = bus.unique_name().map(|name| name.as_str());
    let name = name.unwrap_or_default().trim_start_matches(':');
    let token = "rustybrowser";
    let path = format!(
        "/org/freedesktop/portal/desktop/request/{}/{token}",
        name.replace('.', "_")
    );
    // The answer may come before the call returns.
    let request = Proxy::new(&bus, PORTAL, path, "org.freedesktop.portal.Request").await?;
    let mut answers = request.receive_signal("Response").await?;

    let portal = Proxy::new(
        &bus,
        PORTAL,
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Print",
    )
    .await?;
    let options = HashMap::from([("handle_token", Variant::from(token))]);
    let file = in_memory(pdf)?;
    portal
        .call_method("Print", &(parent, title, Fd::from(&file), options))
        .await?;
    *writing = None;
    let Some(answer) = answers.next().await else {
        return Ok(false);
    };
    let (code, _): (u32, HashMap<String, OwnedVariant>) = answer.body().deserialize()?;
    // 1 is a no of the person.
    Ok(code <= 1)
}

/// A file that no other program finds, and that is gone once nobody reads it any more.
fn in_memory(bytes: &[u8]) -> io::Result<File> {
    // SAFETY: the name ends with a zero, and nobody else has the new file.
    let mut file = unsafe {
        let file = libc::memfd_create(c"print".as_ptr(), libc::MFD_CLOEXEC);
        if file < 0 {
            return Err(io::Error::last_os_error());
        }
        File::from_raw_fd(file)
    };
    file.write_all(bytes)?;
    file.rewind()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_paper_fits_the_country() {
        assert_eq!(paper_for("en_US.UTF-8"), Paper::LETTER);
        assert_eq!(paper_for("fr_CA"), Paper::LETTER);
        assert_eq!(paper_for("en_GB.UTF-8"), Paper::A4);
        assert_eq!(paper_for("C.UTF-8"), Paper::A4);
        assert_eq!(paper_for(""), Paper::A4);
    }
}
