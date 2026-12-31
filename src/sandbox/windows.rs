//! The Windows sandbox: an AppContainer of its own for each content process.
//!
//! Windows can only put a process in an AppContainer when it starts, and Servo starts content
//! processes in the normal way. So the process that Servo starts is only a launcher: it starts
//! the same command again inside the sandbox, and ends.
//!
//! The usual way to start a process in an AppContainer needs a registered profile, which leaves a
//! folder and registry keys behind after a crash. Instead, the launcher makes the token for the
//! sandboxed process itself, like Chromium does.
//!
//! A sandboxed process can't open other processes, which is how `ipc-channel` normally passes
//! channels and shared memory on. Our copy of it in `vendor` has a broker for that, which runs in
//! the browser process.

use std::error::Error;
use std::ffi::{OsString, c_void};
use std::io::{self, Write};
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::ptr::{from_mut, from_ref, null, null_mut};

use ipc_channel::broker::{self, Connection};
use windows_sys::Win32::Foundation::{
    ERROR_SUCCESS, HANDLE, HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation,
};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, SE_FILE_OBJECT, SetEntriesInAclW,
    SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::DeriveAppContainerSidFromAppContainerName;
use windows_sys::Win32::Security::{
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, FreeSid, GetTokenInformation, NO_INHERITANCE,
    PSID, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID,
    TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY, TokenIsAppContainer,
    WinBuiltinAnyPackageSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType,
};
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    InitializeProcThreadAttributeList, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute,
};
use windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;

/// Environment variables a content process may see. Others can hold passwords or access keys.
const ALLOWED_ENVIRONMENT: &[&str] = &[
    "RUST_BACKTRACE",
    "RUST_LOG",
    super::MOTION,
    "SystemRoot",
    "TZ",
];

/// Tells launchers how to reach the broker.
const BROKER: &str = "RUSTYBROWSER_BROKER";

/// Tells a sandboxed process which handles it got from its launcher.
const HANDLES: &str = "RUSTYBROWSER_HANDLES";

/// Protections against attacks on the process itself. Each group of four bits is one setting, and
/// 1 turns it on. The names are those in the Windows documentation, without their long prefix.
const MITIGATIONS: u64 = 1 << 8 // FORCE_RELOCATE_IMAGES
    | 1 << 12 // HEAP_TERMINATE
    | 1 << 16 // BOTTOM_UP_ASLR
    | 1 << 20 // HIGH_ENTROPY_ASLR
    | 1 << 24 // STRICT_HANDLE_CHECKS
    | 1 << 32 // EXTENSION_POINT_DISABLE
    | 1 << 44 // BLOCK_NON_MICROSOFT_BINARIES, which leaves our own program alone
    | 1 << 48 // FONT_DISABLE, which leaves DirectWrite alone
    | 1 << 52 // IMAGE_LOAD_NO_REMOTE
    | 1 << 56 // IMAGE_LOAD_NO_LOW_LABEL
    | 1 << 60; // IMAGE_LOAD_PREFER_SYSTEM32

/// Called in every process before anything else. Makes sure that no library is loaded from the
/// current folder or the PATH, where someone else may have put one with the same name.
pub fn load_only_trusted_libraries() -> io::Result<()> {
    // SAFETY: the call takes no pointers.
    succeeded(unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
    })
}

/// Called in the browser process at startup, before it creates any channel.
pub fn check() -> Result<(), Box<dyn Error>> {
    share_runtime();
    let name = broker::start()?;
    // SAFETY: on Windows, changing the environment is safe while other threads run.
    unsafe { std::env::set_var(BROKER, name) };
    Ok(())
}

/// Microsoft's C++ runtime, which a release has beside the program. Sandboxed processes take it from there
/// if the computer doesn't have it. The browser, the vault and the start program always do, and an update
/// doesn't change the copy of the start program.
const RUNTIME: [&str; 3] = ["msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"];

/// Sandboxed processes can't read the person's files, so they need a permission for the runtime. Without
/// it, they wouldn't even start. This may fail in a folder that needs an administrator, such as
/// `Program Files`, but sandboxed processes can read those anyway.
fn share_runtime() {
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    for file in RUNTIME.map(|name| program.with_file_name(name)) {
        if file.exists()
            && let Err(error) = let_sandboxes_read(&file)
        {
            let file = file.display();
            // The test of the decoders has no `crate::app::log`, and `eprintln!` could end the browser.
            let _ = writeln!(io::stderr(), "Pages may not be able to use {file}: {error}");
        }
    }
}

fn let_sandboxes_read(file: &Path) -> io::Result<()> {
    let done = |code| match code {
        ERROR_SUCCESS => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    };
    let file = wide(file.into());
    let mut everyone = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut size = SECURITY_MAX_SID_SIZE;
    let (mut old, mut new, mut descriptor) = (null_mut(), null_mut(), null_mut());
    // SAFETY: the name ends with a zero, and the pointers are null where that is allowed, or to values
    // that outlive the calls. `old` is a part of `descriptor`, which is only freed at the end, as is
    // `new`. Freeing null does nothing.
    unsafe {
        succeeded(CreateWellKnownSid(
            WinBuiltinAnyPackageSid,
            null_mut(),
            everyone.as_mut_ptr().cast(),
            &mut size,
        ))?;
        let access = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                ptstrName: everyone.as_mut_ptr().cast(),
                ..Default::default()
            },
        };
        let result = done(GetNamedSecurityInfoW(
            file.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut old,
            null_mut(),
            &mut descriptor,
        ))
        .and_then(|()| done(SetEntriesInAclW(1, &access, old, &mut new)))
        .and_then(|()| {
            done(SetNamedSecurityInfoW(
                file.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                new,
                null(),
            ))
        });
        LocalFree(new.cast());
        LocalFree(descriptor);
        result
    }
}

/// Called in a content process before anything else. The token names the channel to the browser.
///
/// The first time, this starts the sandboxed process and ends this one. In the sandboxed process,
/// it returns.
pub fn enter(token: &str) -> Result<(), Box<dyn Error>> {
    let Some(handles) = std::env::var_os(HANDLES) else {
        launch(token)?;
        std::process::exit(0);
    };
    if !is_sandboxed()? {
        return Err("this process should be in the sandbox, but isn't".into());
    }
    let handles = handles.into_string().map_err(|_| "invalid handles")?;
    let (broker, channel) = handles.split_once(' ').ok_or("missing handle")?;
    let handles = [broker.parse::<usize>()?, channel.parse::<usize>()?];
    // SAFETY: the launcher made sure that this process inherited these handles, and nothing else
    // in this process knows about them.
    unsafe { broker::join(handles.map(|handle| handle as RawHandle), token)? };
    Ok(())
}

fn is_sandboxed() -> io::Result<bool> {
    let token = own_token(TOKEN_QUERY)?;
    let mut is_app_container = 0u32;
    let mut size = 0;
    // SAFETY: the pointers are to local variables, and the size is that of the variable.
    succeeded(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIsAppContainer,
            from_mut(&mut is_app_container).cast(),
            size_of::<u32>() as u32,
            &mut size,
        )
    })?;
    Ok(is_app_container != 0)
}

fn own_token(access: u32) -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: `token` can hold the new handle, which has no other owner.
    unsafe {
        succeeded(OpenProcessToken(GetCurrentProcess(), access, &mut token))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

/// A copy of this process's token that puts a process into the AppContainer, without capabilities.
fn sandbox_token(container: &AppContainerSid) -> io::Result<OwnedHandle> {
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtCreateLowBoxToken(
            token: *mut HANDLE,
            original: HANDLE,
            access: u32,
            attributes: *const c_void,
            package: PSID,
            capability_count: u32,
            capabilities: *const SID_AND_ATTRIBUTES,
            handle_count: u32,
            handles: *const HANDLE,
        ) -> i32;
        fn RtlNtStatusToDosError(status: i32) -> u32;
    }
    const ACCESS: u32 = TOKEN_ADJUST_DEFAULT
        | TOKEN_ADJUST_SESSIONID
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_DUPLICATE
        | TOKEN_QUERY;

    let own = own_token(ACCESS)?;
    let mut token = null_mut();
    // SAFETY: the pointers are null where that is allowed, or to values that outlive the call. The
    // new handle has no other owner.
    unsafe {
        let status = NtCreateLowBoxToken(
            &mut token,
            own.as_raw_handle(),
            ACCESS,
            null(),
            container.0,
            0,
            null(),
            0,
            null(),
        );
        if status < 0 {
            let code = RtlNtStatusToDosError(status);
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

/// Starts this same command again, inside the sandbox.
fn launch(token: &str) -> Result<(), Box<dyn Error>> {
    let broker = std::env::var(BROKER).map_err(|_| "the browser did not start a broker")?;
    let connection = Connection::open(&broker, token)?;
    let handles = connection.handles();
    let log = log_output();
    let inherited: Vec<HANDLE> = handles.into_iter().chain(log).collect();
    for &handle in &inherited {
        // SAFETY: the connection and the standard error output keep these handles open.
        succeeded(unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
        })?;
    }

    // Each process gets an AppContainer with a name of its own, so that they can't reach each
    // other either. It has no capabilities, so it can't use the network.
    let container = AppContainerSid::new(&format!("RustyBrowser.{token}"))?;
    let sandbox_token = sandbox_token(&container)?;
    let job = single_process_job()?;
    let jobs = [job.as_raw_handle()];
    let child_processes = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;

    let mut attributes = Attributes::new(4)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &inherited[..])?;
    attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY, &MITIGATIONS)?;
    attributes.set(PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, &child_processes)?;

    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attributes.list();
    if let Some(log) = log {
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdOutput = log;
        startup.StartupInfo.hStdError = log;
    }

    let program = wide(std::env::current_exe()?.into_os_string());
    let environment = environment(&handles);
    // The current folder stays open while a process runs, so use one that is always there.
    let system_root = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
    let folder = wide(system_root);
    let mut process = PROCESS_INFORMATION::default();

    // SAFETY: all pointers are to values that outlive the call, and the strings end with a zero.
    // The new handles have no other owner.
    let (process, thread, id) = unsafe {
        // Windows may write to the command line, so it needs a copy.
        let command_line = GetCommandLineW();
        let length = (0..).take_while(|&i| *command_line.add(i) != 0).count();
        let mut command_line = std::slice::from_raw_parts(command_line, length + 1).to_vec();
        succeeded(CreateProcessAsUserW(
            sandbox_token.as_raw_handle(),
            program.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | DETACHED_PROCESS
                | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            folder.as_ptr(),
            from_ref(&startup).cast(),
            &mut process,
        ))?;
        (
            OwnedHandle::from_raw_handle(process.hProcess),
            OwnedHandle::from_raw_handle(process.hThread),
            process.dwProcessId,
        )
    };

    let introduced = connection.introduce(id);
    // The broker can end the process from now on. If this launcher is ended before, the process ends
    // with its job.
    let started = introduced.and_then(|()| limit(&job, 0)).and_then(|()| {
        // SAFETY: the handle is that of the suspended thread.
        match unsafe { ResumeThread(thread.as_raw_handle()) } {
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    });
    if started.is_err() {
        // SAFETY: the handle is that of the process that was just created.
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
    }
    Ok(started?)
}

/// Where messages for developers go, if that is a file or another program. A sandboxed process
/// can't use a console window.
fn log_output() -> Option<HANDLE> {
    let log = std::io::stderr().as_raw_handle();
    // SAFETY: the call takes no pointers, and any handle is fine.
    let kind = unsafe { GetFileType(log) };
    matches!(kind, FILE_TYPE_DISK | FILE_TYPE_PIPE).then_some(log)
}

/// A job that allows no second process. Closing its handle ends the process in it.
fn single_process_job() -> io::Result<OwnedHandle> {
    // SAFETY: the pointers are null, and the new handle has no other owner.
    let job = unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(job)
    };
    limit(&job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
    Ok(job)
}

/// The limit of one process always stays.
fn limit(job: &OwnedHandle, others: JOB_OBJECT_LIMIT) -> io::Result<()> {
    let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_ACTIVE_PROCESS | others,
            ActiveProcessLimit: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the pointer is to `limits`, whose size is passed along.
    succeeded(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        )
    })
}

/// The environment for the sandboxed process, in the form that Windows wants.
fn environment(handles: &[HANDLE; 2]) -> Vec<u16> {
    let mut block = Vec::new();
    for name in ALLOWED_ENVIRONMENT {
        if let Some(value) = std::env::var_os(name) {
            let mut entry = OsString::from(name);
            entry.push("=");
            entry.push(value);
            block.extend(wide(entry));
        }
    }
    let [broker, channel] = handles.map(|handle| handle as usize);
    block.extend(wide(format!("{HANDLES}={broker} {channel}").into()));
    block.push(0);
    block
}

fn wide(text: OsString) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

fn succeeded(result: i32) -> io::Result<()> {
    match result {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// The identity of an AppContainer, which Windows computes from its name.
struct AppContainerSid(PSID);

impl AppContainerSid {
    fn new(name: &str) -> io::Result<Self> {
        let name = wide(name.into());
        let mut sid = null_mut();
        // SAFETY: the name ends with a zero, and `sid` can hold the pointer.
        let result = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        Ok(Self(sid))
    }
}

impl Drop for AppContainerSid {
    fn drop(&mut self) {
        // SAFETY: the pointer came from the function above, which says to free it like this.
        unsafe { FreeSid(self.0) };
    }
}

/// Settings for a new process. They borrow the values, which must outlive them.
struct Attributes<'a> {
    // The list must be aligned like a pointer.
    buffer: Vec<usize>,
    values: std::marker::PhantomData<&'a c_void>,
}

impl<'a> Attributes<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: without a list, the call only stores the size it needs, and reports an error.
        // The second call gets a buffer of at least that size.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size);
            let mut buffer = vec![0; size.div_ceil(size_of::<usize>())];
            succeeded(InitializeProcThreadAttributeList(
                buffer.as_mut_ptr().cast(),
                count,
                0,
                &mut size,
            ))?;
            Ok(Self {
                buffer,
                values: std::marker::PhantomData,
            })
        }
    }

    fn set<T: ?Sized>(&mut self, attribute: u32, value: &'a T) -> io::Result<()> {
        // SAFETY: the list was initialized, and it keeps `value` borrowed.
        succeeded(unsafe {
            UpdateProcThreadAttribute(
                self.list(),
                0,
                attribute as usize,
                from_ref(value).cast(),
                size_of_val(value),
                null_mut(),
                null(),
            )
        })
    }

    fn list(&mut self) -> *mut c_void {
        self.buffer.as_mut_ptr().cast()
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was initialized, and nothing uses it anymore.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

#[cfg(test)]
mod tests;
