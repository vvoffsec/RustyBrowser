//! Windows: the connection is two pipes without a name, one for each direction. The vault
//! inherits exactly those two handles, and its environment says which they are.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{
    AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle, RawHandle,
};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    DuplicateHandle, FILETIME, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemDirectoryW, GetSystemWindowsDirectoryW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetProcessTimes, InitializeProcThreadAttributeList, OpenProcess,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::{Connection, TIME_TO_FINISH, VARIABLE, Vault};
use crate::harden::{AccessAtStart, close_later_threads};
use crate::{Error, Result};

pub type Stream = File;

/// The longest path that Windows has, in UTF-16 units.
const LONGEST_PATH: usize = 32 * 1024;

/// What the vault, and the parts of Windows that it uses, need to find their files. Windows keeps
/// the places of many folders in terms of these, and its dialogs look them up. The drive and the
/// folder of Windows itself are added separately.
const ENVIRONMENT: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "HOMEDRIVE",
    "HOMEPATH",
    "HOMESHARE",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
];

/// The running vault. Dropping it ends the vault.
#[derive(Debug)]
pub struct Child {
    process: OwnedHandle,
    id: u32,
    /// Windows ends the vault when the last handle to this closes, so also if the browser crashes.
    _job: OwnedHandle,
}

impl Child {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Waits for the vault to end, but not longer than `limit`. True if it has ended.
    pub fn wait(&mut self, limit: Duration) -> Result<bool> {
        // The very largest number would mean forever.
        let limit =
            u32::try_from(limit.as_millis()).map_or(u32::MAX - 1, |ms| ms.min(u32::MAX - 1));
        // SAFETY: the handle is open.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), limit) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error().into()),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if !self.wait(TIME_TO_FINISH).unwrap_or(false) {
            // Nothing breaks: files are replaced as a whole or not at all.
            // SAFETY: the handle is open, and came with the right to do this.
            unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
            let _ = self.wait(TIME_TO_FINISH);
        }
    }
}

pub fn start(program: &Path) -> Result<Vault> {
    // These pipes have no name, and can't be inherited yet.
    let (others_input, own_output) = io::pipe()?;
    let (own_input, others_output) = io::pipe()?;
    let (others_input, others_output) = (
        OwnedHandle::from(others_input),
        OwnedHandle::from(others_output),
    );
    // For a moment, a program that another thread starts without such a list could inherit them
    // as well. They're closed on this side as soon as the vault has them.
    set_inheritable(&others_input, true)?;
    set_inheritable(&others_output, true)?;

    let handles = [others_input.as_raw_handle(), others_output.as_raw_handle()];
    let job = job()?;
    let jobs = [job.as_raw_handle()];
    let mut attributes = Attributes::new(2)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // No standard input or output. Without this, the vault would get the numbers of the browser's
    // handles, which mean nothing there or something else.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.lpAttributeList = attributes.list();

    let environment = environment(handles)?;
    // Windows looks for libraries in the working folder too, so it's one that only Windows and
    // administrators can write to.
    let folder = wide(system_folder(GetSystemDirectoryW)?.as_os_str())?;
    let path = wide(program.as_os_str())?;
    // The first argument, in quotes because of spaces. A path can't contain quotes itself.
    let mut quoted = OsString::from("\"");
    quoted.push(program);
    quoted.push("\"");
    let mut command_line = wide(&quoted)?;

    // So that no program can open the vault before it protects itself.
    let (process_access, thread_access) = (
        AccessAtStart::of_process()?,
        AccessAtStart::of_first_thread()?,
    );

    let mut started = PROCESS_INFORMATION::default();
    // SAFETY: all texts end with a zero, the environment with two, and everything that is
    // pointed to, also by the attributes, lives until the end of this function. The flags say
    // that the environment is UTF-16 and that the startup information is the longer kind.
    let result = unsafe {
        CreateProcessW(
            path.as_ptr(),
            command_line.as_mut_ptr(),
            &process_access.attributes(),
            &thread_access.attributes(),
            1,
            CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT
                | DETACHED_PROCESS,
            environment.as_ptr().cast(),
            folder.as_ptr(),
            (&raw const startup).cast(),
            &mut started,
        )
    };
    succeeded(result)?;
    // SAFETY: the call succeeded, so both handles are open and belong to this function.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(started.hProcess),
            OwnedHandle::from_raw_handle(started.hThread),
        )
    };
    // If something fails from here on, the job ends with this function and takes the vault along.
    close_later_threads(&process)?;
    // SAFETY: the handle is open.
    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
        return Err(io::Error::last_os_error().into());
    }
    let process = only_wait_and_end(&process)?;
    Ok(Vault {
        connection: Connection::new(
            OwnedHandle::from(own_input).into(),
            OwnedHandle::from(own_output).into(),
        ),
        child: Child {
            process,
            id: started.dwProcessId,
            _job: job,
        },
    })
}

pub fn connect(value: &str) -> Result<Connection> {
    const NONE: Error = Error::Refused("there is no connection to the browser");

    let (input, output) = value.split_once(',').ok_or(NONE)?;
    let take = |number: &str| -> Result<OwnedHandle> {
        let handle = number.parse::<usize>().map_err(|_| NONE)? as HANDLE;
        // SAFETY: only right for an open handle, but memory is safe with any number. If the vault
        // has asked Windows to be strict about wrong handles, it ends here, which is fine too.
        if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
            return Err(NONE);
        }
        // SAFETY: the handle is open. The browser put it in the environment for this function,
        // which runs once, so nothing else in the vault uses it.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    };
    if input == output {
        return Err(NONE);
    }
    let (input, output) = (take(input)?, take(output)?);
    set_inheritable(&input, false)?;
    set_inheritable(&output, false)?;
    Ok(Connection::new(input.into(), output.into()))
}

/// The first handle to a new process allows everything, also reading its memory, whatever the
/// vault does to protect itself later. A browser that is hacked afterwards must not find that.
fn only_wait_and_end(process: &OwnedHandle) -> Result<OwnedHandle> {
    let mut limited = null_mut();
    // SAFETY: the handles for this process and the vault are valid, and there is a place for the
    // new one.
    succeeded(unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            process.as_raw_handle(),
            GetCurrentProcess(),
            &mut limited,
            PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
            0,
            0,
        )
    })?;
    owned(limited)
}

/// A group for the vault alone that ends together with its last handle.
fn job() -> Result<OwnedHandle> {
    // SAFETY: neither a name nor special rights are given, which is allowed.
    let job = unsafe { CreateJobObjectW(null(), null()) };
    let job = owned(job)?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the kind of information, the pointer and the size belong together.
    succeeded(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })?;
    Ok(job)
}

/// More settings for a new process. The values must live until the process has started.
struct Attributes<'a> {
    // Numbers, so that the memory is aligned for pointers.
    memory: Vec<usize>,
    values: std::marker::PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(count: u32) -> Result<Self> {
        let mut size = 0;
        // SAFETY: without memory, the call only says how much it needs. It "fails" by design.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut memory = vec![0_usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: the memory has at least the size that the call asked for.
        succeeded(unsafe {
            InitializeProcThreadAttributeList(memory.as_mut_ptr().cast(), count, 0, &mut size)
        })?;
        Ok(Self {
            memory,
            values: std::marker::PhantomData,
        })
    }

    fn list(&mut self) -> *mut c_void {
        self.memory.as_mut_ptr().cast()
    }

    fn set(&mut self, attribute: u32, handles: &'a [HANDLE]) -> Result<()> {
        // SAFETY: the list is ready for use, both attributes that are used here take a list of
        // handles and its size in bytes, and the handles live as long as this value.
        succeeded(unsafe {
            UpdateProcThreadAttribute(
                self.list(),
                0,
                attribute as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        })
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was made by `new`, and nothing uses it any more.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

/// `NAME=value` for each variable, each with a zero at the end, and one more at the very end.
fn environment(handles: [RawHandle; 2]) -> Result<Vec<u16>> {
    let windows = system_folder(GetSystemWindowsDirectoryW)?;
    let drive = windows.components().next();
    let drive = drive.map(|drive| drive.as_os_str().to_owned());
    let [input, output] = handles.map(|handle| handle as usize);
    let mut variables: Vec<(&str, OsString)> = ENVIRONMENT
        .iter()
        .filter_map(|name| Some((*name, std::env::var_os(name)?)))
        .collect();
    variables.extend([
        (VARIABLE, format!("{input},{output}").into()),
        // Windows finds some of its libraries through these, so ask it and not the environment.
        ("SYSTEMDRIVE", drive.unwrap_or_default()),
        ("SYSTEMROOT", windows.clone().into()),
        ("WINDIR", windows.into()),
    ]);
    // Windows expects this order.
    variables.sort_unstable();

    let mut block = Vec::new();
    for (name, value) in variables {
        let mut line = OsString::from(name);
        line.push("=");
        line.push(value);
        block.extend(wide(&line)?);
    }
    block.push(0);
    Ok(block)
}

fn system_folder(ask: unsafe extern "system" fn(*mut u16, u32) -> u32) -> Result<PathBuf> {
    let mut path = vec![0; LONGEST_PATH];
    // SAFETY: both functions that are used here write a path into the buffer, whose size is right.
    let length = unsafe { ask(path.as_mut_ptr(), path.len() as u32) };
    match path.get(..length as usize) {
        Some(path) if !path.is_empty() => Ok(OsString::from_wide(path).into()),
        _ => Err(io::Error::last_os_error().into()),
    }
}

pub fn own_and_parent_program() -> Result<(PathBuf, PathBuf)> {
    // SAFETY: this isn't a real handle, but one that always means this process. It's never closed.
    let own = unsafe { BorrowedHandle::borrow_raw(GetCurrentProcess()) };
    let parent = parent_id(std::process::id())?;
    // SAFETY: takes no pointers.
    let parent = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, parent) })?;
    let parent = parent.as_handle();
    // The number of a program that has ended can be given to a new one.
    if start_time(parent)? > start_time(own)? {
        return Err(Error::NotFound);
    }
    Ok((program(own)?, program(parent)?))
}

fn parent_id(process: u32) -> Result<u32> {
    // SAFETY: takes no pointers.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    let snapshot = owned(snapshot)?;
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the handle is open, and the entry says its own size.
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32ProcessID == process {
            return Ok(entry.th32ParentProcessID);
        }
        // SAFETY: as above.
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(Error::NotFound)
}

fn start_time(process: BorrowedHandle) -> Result<u64> {
    let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the handle is open, and each time has its own place.
    succeeded(unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut start,
            &mut end,
            &mut kernel,
            &mut user,
        )
    })?;
    Ok(u64::from(start.dwHighDateTime) << 32 | u64::from(start.dwLowDateTime))
}

fn program(process: BorrowedHandle) -> Result<PathBuf> {
    let mut path = vec![0; LONGEST_PATH];
    let mut length = path.len() as u32;
    // SAFETY: the handle is open, and the length is that of the buffer.
    succeeded(unsafe {
        QueryFullProcessImageNameW(
            process.as_raw_handle(),
            PROCESS_NAME_WIN32,
            path.as_mut_ptr(),
            &mut length,
        )
    })?;
    let path = path.get(..length as usize).ok_or(Error::NotFound)?;
    Ok(OsString::from_wide(path).into())
}

fn set_inheritable(handle: &OwnedHandle, inheritable: bool) -> Result<()> {
    let flags = if inheritable { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: the handle is open.
    succeeded(unsafe { SetHandleInformation(handle.as_raw_handle(), HANDLE_FLAG_INHERIT, flags) })
}

/// UTF-16 with a zero at the end.
fn wide(text: &OsStr) -> Result<Vec<u16>> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
    }
    wide.push(0);
    Ok(wide)
}

/// Takes over a handle that a call has just returned. Call this right after it.
fn owned(handle: HANDLE) -> Result<OwnedHandle> {
    // Different calls use different values for failure.
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: the callers pass a new handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// For calls that return zero when they fail. Call this right after them.
fn succeeded(result: i32) -> Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(test)]
pub fn connection_for_tests() -> (Connection, io::PipeWriter) {
    let (input, others_output) = io::pipe().unwrap();
    let (_, output) = io::pipe().unwrap();
    let connection = Connection::new(
        OwnedHandle::from(input).into(),
        OwnedHandle::from(output).into(),
    );
    (connection, others_output)
}
