//! Makes sure web content processes never outlive the browser, even if it crashes, and that the
//! browser never outlives its window.

use std::time::Duration;

/// Called when the browser window closes. Ends the browser if Servo takes longer than `limit` to
/// shut down: it waits for every page to finish, so a page process that crashed would keep the
/// browser running forever. Nothing is lost, because the browser doesn't save anything yet.
pub fn exit_within(limit: Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        std::process::exit(0);
    });
}

/// Called in the browser process before Servo starts any content process.
///
/// Puts the browser in a job object that Windows ends together with the browser. Content
/// processes join the same job automatically.
#[cfg(windows)]
pub fn tie_children_to_browser() -> std::io::Result<()> {
    use std::io::Error;
    use std::mem::size_of;
    use std::ptr::{from_ref, null};

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

    // SAFETY: the pointers are null or point to `limits`, which outlives the calls, and the size
    // passed is the size of `limits`. The job handle is left open on purpose: Windows closes it
    // when the browser exits, and that is what ends the content processes.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null()
            || SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                from_ref(&limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            return Err(Error::last_os_error());
        }
    }
    Ok(())
}

/// Called in the browser process. Unix content processes watch the browser themselves instead.
#[cfg(unix)]
pub fn tie_children_to_browser() -> std::io::Result<()> {
    Ok(())
}

/// Called in a content process: exits as soon as the browser that started it is gone.
#[cfg(unix)]
pub fn exit_with_browser() -> std::io::Result<()> {
    use std::os::unix::process::parent_id;

    let browser = parent_id();
    std::thread::Builder::new()
        .name("BrowserWatch".into())
        .spawn(move || {
            // The system gives a process a new parent when its own parent ends.
            while parent_id() == browser {
                std::thread::sleep(Duration::from_millis(500));
            }
            std::process::exit(0);
        })?;
    Ok(())
}

/// Called in a content process. On Windows the job object already covers this.
#[cfg(windows)]
pub fn exit_with_browser() -> std::io::Result<()> {
    Ok(())
}
