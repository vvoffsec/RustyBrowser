//! Dates the way people read them, in the time zone of this computer.

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Year, month from 1, day, hour and minute.
type Local = (i32, usize, u32, u32, u32);

/// Such as `29 December 2026, 14:05`. Takes seconds since 1970.
pub fn date(seconds: u64) -> String {
    let Some((year, month, day, hour, minute)) = local(seconds) else {
        return "an unknown time".into();
    };
    let month = MONTHS.get(month.wrapping_sub(1)).unwrap_or(&"?");
    format!("{day} {month} {year}, {hour}:{minute:02}")
}

/// Such as `2026-12-29`, for the name of a file.
pub fn day(seconds: u64) -> String {
    let (year, month, day, ..) = local(seconds).unwrap_or_default();
    format!("{year}-{month:02}-{day:02}")
}

#[cfg(unix)]
fn local(seconds: u64) -> Option<Local> {
    let seconds = libc::time_t::try_from(seconds).ok()?;
    // SAFETY: all zeros is a valid `tm`: numbers, and a pointer that may be null.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are to whole values of the right types.
    if unsafe { libc::localtime_r(&seconds, &mut parts) }.is_null() {
        return None;
    }
    let part = |number| u32::try_from(number).ok();
    let month = usize::try_from(parts.tm_mon).ok()? + 1;
    let (day, hour) = (part(parts.tm_mday)?, part(parts.tm_hour)?);
    let year = parts.tm_year.checked_add(1900)?;
    Some((year, month, day, hour, part(parts.tm_min)?))
}

#[cfg(windows)]
fn local(seconds: u64) -> Option<Local> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    // Windows counts tenths of a microsecond since 1601.
    let ticks = seconds
        .checked_add(11_644_473_600)?
        .checked_mul(10_000_000)?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut everywhere = SYSTEMTIME::default();
    let mut here = SYSTEMTIME::default();
    // SAFETY: all pointers are to whole values of the right types, and null stands for the time zone
    // of this computer.
    let worked = unsafe {
        FileTimeToSystemTime(&file, &mut everywhere) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &everywhere, &mut here) != 0
    };
    worked.then(|| {
        let month = usize::from(here.wMonth);
        let (day, hour) = (u32::from(here.wDay), u32::from(here.wHour));
        (
            i32::from(here.wYear),
            month,
            day,
            hour,
            u32::from(here.wMinute),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_can_be_read() {
        // The middle of a month and a year, so that the time zone doesn't matter.
        let text = date(1_781_524_800);
        assert!(text.contains("June 2026, "), "{text}");
        assert!(day(1_781_524_800).starts_with("2026-06-1"));
        // The system still knows the first two, but their years don't fit any more.
        for far in [67_767_976_250_000_000, 67_768_036_191_676_799, u64::MAX] {
            assert_eq!(date(far), "an unknown time");
            assert_eq!(day(far), "0-00-00");
        }
    }
}
