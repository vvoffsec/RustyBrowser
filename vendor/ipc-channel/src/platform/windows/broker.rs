//! Lets processes in a sandbox exchange handles without any access to other processes.
//!
//! Normally, a process that sends a handle opens the receiving process and puts a copy there.
//! Windows gives a process that can do this full control over the other one, so a sandbox can't
//! allow it. With a broker, the sender gives the handle to the browser process and gets a random
//! ticket. The message carries the ticket, and the receiver trades it for the handle. Only the
//! browser process needs access to the others.
//!
//! There are three roles:
//!
//! 1. The browser process calls [`start`] before it creates any channel.
//! 2. An unsandboxed launcher calls [`Connection::open`], starts the sandboxed process, and tells
//!    the broker about it with [`Connection::introduce`].
//! 3. The sandboxed process inherits the two handles and calls [`join`].

use std::{
    collections::HashMap,
    ffi::c_void,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    mem::{size_of, size_of_val},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, RawHandle},
    },
    ptr,
    sync::{LazyLock, Mutex, OnceLock},
    thread,
    time::Duration,
};

use uuid::Uuid;
use windows::{
    core::{Error as WinError, HSTRING, PWSTR},
    Win32::{
        Foundation::{
            DuplicateHandle, DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, ERROR_ACCESS_DENIED,
            ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, NTSTATUS, UNICODE_STRING,
        },
        Storage::FileSystem::{
            FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
            FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
            FILE_SHARE_WRITE, PIPE_ACCESS_DUPLEX, SYNCHRONIZE,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeInfo,
                WaitNamedPipeW, NAMED_PIPE_MODE, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_BYTE, PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES,
            },
            Threading::{
                GetCurrentProcess, OpenProcess, TerminateProcess, PROCESS_ACCESS_RIGHTS,
                PROCESS_DUP_HANDLE, PROCESS_TERMINATE,
            },
        },
    },
};

use super::{make_pipe_name, WinHandle, PIPE_BUFFER_SIZE};

/// What this process does. Not set in programs that don't use a broker.
static ROLE: OnceLock<Role> = OnceLock::new();

/// The sandboxed processes that can be ended, by the id of their launcher.
static PROCESSES: LazyLock<Mutex<HashMap<u32, WinHandle>>> = LazyLock::new(Mutex::default);

enum Role {
    /// The handles waiting for their receiver, by ticket.
    Broker(Mutex<HashMap<u128, WinHandle>>),
    Sandboxed {
        broker: Mutex<File>,
        /// The one named channel this process may connect to.
        first_channel: Mutex<Option<(String, WinHandle)>>,
    },
}

/// Requests are one of these and a number. The answer is a number, which is zero after a failure.
const INTRODUCE: u8 = 1;
const DEPOSIT: u8 = 2;
const COLLECT: u8 = 3;

/// How many handles of one sandboxed process may wait for their receiver.
const MAX_WAITING_HANDLES: usize = 10_000;

fn denied() -> WinError {
    WinError::from_hresult(ERROR_ACCESS_DENIED.to_hresult())
}

/// Whether handles travel by ticket.
pub(super) fn is_used() -> bool {
    ROLE.get().is_some()
}

/// Whether this process runs in the sandbox, which doesn't allow it to create named pipes.
pub(super) fn is_sandboxed() -> bool {
    matches!(ROLE.get(), Some(Role::Sandboxed { .. }))
}

/// Gives a handle to the broker, and returns the ticket for it.
pub(super) fn deposit(mut handle: WinHandle) -> Result<u128, WinError> {
    match ROLE.get() {
        Some(Role::Broker(waiting)) => Ok(keep(waiting, handle)),
        Some(Role::Sandboxed { broker, .. }) => {
            // The broker takes the handle out of this process.
            let raw = handle.take_raw();
            request(broker, DEPOSIT, raw.0 as usize as u128)
        },
        None => Err(denied()),
    }
}

/// Trades a ticket for its handle. Each ticket works once.
pub(super) fn collect(ticket: u128) -> Result<WinHandle, WinError> {
    match ROLE.get() {
        Some(Role::Broker(waiting)) => waiting.lock().unwrap().remove(&ticket).ok_or_else(denied),
        Some(Role::Sandboxed { broker, .. }) => {
            let raw = request(broker, COLLECT, ticket)?;
            Ok(WinHandle::new(HANDLE(raw as usize as _)))
        },
        None => Err(denied()),
    }
}

/// In a sandboxed process, the channel with this name, if it is the one it may connect to.
pub(super) fn take_first_channel(name: &str) -> Option<Result<WinHandle, WinError>> {
    let Some(Role::Sandboxed { first_channel, .. }) = ROLE.get() else {
        return None;
    };
    let channel = first_channel.lock().unwrap().take();
    Some(match channel {
        Some((allowed, handle)) if allowed == name => Ok(handle),
        _ => Err(denied()),
    })
}

/// Creates the two ends of a channel, for the sender and the receiver, as a pipe without a name.
/// Apart from the name, they are like the ones that `create_duplex` makes.
pub(super) fn create_unnamed_pair() -> Result<(WinHandle, WinHandle), WinError> {
    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root: HANDLE,
        name: *const UNICODE_STRING,
        attributes: u32,
        security_descriptor: *const c_void,
        security_quality: *const c_void,
    }
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtOpenFile(
            handle: *mut HANDLE,
            access: u32,
            attributes: *const ObjectAttributes,
            status: *mut [usize; 2],
            share: u32,
            options: u32,
        ) -> NTSTATUS;
        fn NtCreateNamedPipeFile(
            handle: *mut HANDLE,
            access: u32,
            attributes: *const ObjectAttributes,
            status: *mut [usize; 2],
            share: u32,
            disposition: u32,
            options: u32,
            message_type: u32,
            message_mode: u32,
            nonblocking: u32,
            max_instances: u32,
            inbound_quota: u32,
            outbound_quota: u32,
            timeout: *const i64,
        ) -> NTSTATUS;
    }
    const FILE_CREATE: u32 = 2;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
    const FILE_PIPE_MESSAGE_TYPE: u32 = 1;
    const FILE_PIPE_MESSAGE_MODE: u32 = 1;
    const ACCESS: u32 = FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0;
    // In units of 100 nanoseconds. Nothing waits for these pipes, but a value is required.
    const TIMEOUT: i64 = -500_000;

    let device = HSTRING::from(r"\Device\NamedPipe\");
    let device_name = UNICODE_STRING {
        Length: (device.len() * 2) as u16,
        MaximumLength: (device.len() * 2) as u16,
        Buffer: PWSTR(device.as_ptr().cast_mut()),
    };
    let no_name = UNICODE_STRING::default();
    let attributes = |root: HANDLE, name: *const UNICODE_STRING| ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root,
        name,
        attributes: 0,
        security_descriptor: ptr::null(),
        security_quality: ptr::null(),
    };
    let share = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0;
    let mut status = [0; 2];

    // SAFETY: all pointers are to values that outlive the calls, which only read the names. Each
    // new handle has no other owner, and closes when this returns early.
    unsafe {
        let mut root = HANDLE::default();
        NtOpenFile(
            &mut root,
            (FILE_READ_ATTRIBUTES | SYNCHRONIZE).0,
            &attributes(HANDLE::default(), &device_name),
            &mut status,
            share,
            FILE_SYNCHRONOUS_IO_NONALERT,
        )
        .ok()?;
        let root = WinHandle::new(root);

        let mut receiver = HANDLE::default();
        NtCreateNamedPipeFile(
            &mut receiver,
            ACCESS,
            &attributes(root.as_raw(), &no_name),
            &mut status,
            share,
            FILE_CREATE,
            0,
            FILE_PIPE_MESSAGE_TYPE,
            FILE_PIPE_MESSAGE_MODE,
            0,
            1,
            PIPE_BUFFER_SIZE as u32,
            0,
            &TIMEOUT,
        )
        .ok()?;
        let receiver = WinHandle::new(receiver);

        let mut sender = HANDLE::default();
        NtOpenFile(
            &mut sender,
            ACCESS,
            &attributes(receiver.as_raw(), &no_name),
            &mut status,
            0,
            FILE_NON_DIRECTORY_FILE,
        )
        .ok()?;
        Ok((WinHandle::new(sender), receiver))
    }
}

fn keep(waiting: &Mutex<HashMap<u128, WinHandle>>, handle: WinHandle) -> u128 {
    // Tickets come from the system's secure random numbers, so a process can't guess one.
    let ticket = Uuid::new_v4().as_u128();
    waiting.lock().unwrap().insert(ticket, handle);
    ticket
}

fn is_waiting(ticket: &u128) -> bool {
    matches!(ROLE.get(), Some(Role::Broker(waiting)) if waiting.lock().unwrap().contains_key(ticket))
}

fn request(broker: &Mutex<File>, kind: u8, value: u128) -> Result<u128, WinError> {
    let answer = exchange(&mut broker.lock().unwrap(), kind, value)?;
    if answer == 0 {
        return Err(denied());
    }
    Ok(answer)
}

fn exchange(mut pipe: &File, kind: u8, value: u128) -> io::Result<u128> {
    let mut message = [0; 17];
    message[0] = kind;
    message[1..].copy_from_slice(&value.to_le_bytes());
    pipe.write_all(&message)?;
    let mut answer = [0; 16];
    pipe.read_exact(&mut answer)?;
    Ok(u128::from_le_bytes(answer))
}

/// Makes this process the broker, and returns the name that launchers need to find it.
///
/// Call this before creating any channel.
pub fn start() -> io::Result<String> {
    let name = format!(r"\\.\pipe\ipc-channel-broker-{}", Uuid::new_v4());
    let first = create_instance(&name, FILE_FLAG_FIRST_PIPE_INSTANCE)?;
    ROLE.set(Role::Broker(Mutex::default()))
        .map_err(|_| io::Error::other("this process already has a role"))?;

    let pipe_name = name.clone();
    thread::Builder::new()
        .name("IpcBroker".into())
        .spawn(move || {
            let mut next = Ok(first);
            while let Ok(pipe) = next {
                // SAFETY: the handle is a pipe that `pipe` keeps open.
                let connected =
                    match unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) } {
                        Ok(()) => true,
                        // The other side was faster.
                        Err(error) => error.code() == ERROR_PIPE_CONNECTED.to_hresult(),
                    };
                // Create the next one first, so that there always is one to connect to.
                next = create_instance(&pipe_name, Default::default());
                while next.is_err() {
                    // The system may be short of memory for a moment.
                    thread::sleep(Duration::from_millis(100));
                    next = create_instance(&pipe_name, Default::default());
                }
                if connected {
                    let _ = thread::Builder::new()
                        .name("IpcBrokerClient".into())
                        .stack_size(128 * 1024)
                        .spawn(move || serve(&pipe));
                }
            }
        })?;
    Ok(name)
}

fn create_instance(name: &str, flags: FILE_FLAGS_AND_ATTRIBUTES) -> io::Result<File> {
    // SAFETY: the name is a valid string that outlives the call, and the new handle has no other
    // owner. Without a security descriptor, only the same user and administrators can connect,
    // and no process in a sandbox can.
    unsafe {
        let pipe = CreateNamedPipeW(
            &HSTRING::from(name),
            PIPE_ACCESS_DUPLEX | flags,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64,
            64,
            0,
            None,
        );
        if pipe == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(pipe.0))
    }
}

/// Answers one sandboxed process, until it ends.
fn serve(mut pipe: &File) {
    let mut process = None;
    let mut deposited = Vec::new();
    let mut message = [0; 17];
    while pipe.read_exact(&mut message).is_ok() {
        let value = u128::from_le_bytes(message[1..].try_into().unwrap());
        let answer = match (message[0], &process) {
            // The launcher says this before the sandboxed process starts to run, so that process
            // can't pass off another one as itself.
            (INTRODUCE, None) => introduced(pipe, value as u32).map(|opened| {
                process = Some(opened);
                1
            }),
            (DEPOSIT, Some(process)) => {
                if deposited.len() >= MAX_WAITING_HANDLES {
                    deposited.retain(is_waiting);
                }
                if deposited.len() < MAX_WAITING_HANDLES {
                    take_from(process, value).inspect(|ticket| deposited.push(*ticket))
                } else {
                    Err(denied())
                }
            },
            (COLLECT, Some(process)) => collect(value).and_then(|handle| put_into(process, handle)),
            _ => Err(denied()),
        };
        if pipe.write_all(&answer.unwrap_or(0).to_le_bytes()).is_err() {
            break;
        }
    }
}

/// Opens a new process, and keeps a handle for `end_process`.
fn introduced(pipe: &File, id: u32) -> Result<WinHandle, WinError> {
    let mut launcher = 0;
    // SAFETY: `launcher` can hold the result.
    unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut launcher)? };
    let process = open_process(PROCESS_TERMINATE, id)?;
    PROCESSES.lock().unwrap().insert(launcher, process);
    open_process(PROCESS_DUP_HANDLE, id)
}

/// Ends the sandboxed process that this launcher has started, if it is still there. Call this once
/// for each launcher, before giving up the handle to it, because Windows uses ids again.
pub fn end_process(launcher: u32) {
    if let Some(process) = PROCESSES.lock().unwrap().remove(&launcher) {
        // SAFETY: the call takes no pointers.
        let _ = unsafe { TerminateProcess(process.as_raw(), 1) };
    }
}

fn open_process(access: PROCESS_ACCESS_RIGHTS, id: u32) -> Result<WinHandle, WinError> {
    // SAFETY: the call takes no pointers, and the new handle has no other owner.
    unsafe { OpenProcess(access, false, id).map(WinHandle::new) }
}

/// Moves a handle out of a sandboxed process, which may not be telling the truth about it.
fn take_from(process: &WinHandle, raw: u128) -> Result<u128, WinError> {
    let mut handle = HANDLE::default();
    // SAFETY: `handle` is valid for the call. A wrong number makes the call fail, or gives a
    // handle that the process has, which is no more than it could do by itself.
    let handle = unsafe {
        DuplicateHandle(
            process.as_raw(),
            HANDLE(raw as usize as _),
            GetCurrentProcess(),
            &mut handle,
            0,
            false,
            DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE,
        )?;
        WinHandle::new(handle)
    };
    // Channels and shared memory are all that messages carry. With a synchronous pipe, everyone
    // who uses it would have to wait for the other side.
    match type_name(&handle).as_deref() {
        Some("Section") => {},
        Some("File") if !is_synchronous(&handle) && keeps_messages_apart(&handle) => {},
        _ => return Err(denied()),
    }
    deposit(handle)
}

/// Moves a handle into a sandboxed process, and returns its number there.
fn put_into(process: &WinHandle, mut handle: WinHandle) -> Result<u128, WinError> {
    let mut remote = HANDLE::default();
    // SAFETY: `remote` is valid for the call. The call closes the original even if it fails, so
    // it is no longer ours to close.
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle.take_raw(),
            process.as_raw(),
            &mut remote,
            0,
            false,
            DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE,
        )?;
    }
    Ok(remote.0 as usize as u128)
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtQueryObject(
        handle: HANDLE,
        class: i32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

/// Whether no process has another handle to the same object. Also `false` if that isn't known.
pub(super) fn is_only_handle(handle: &WinHandle) -> bool {
    const OBJECT_BASIC_INFORMATION: i32 = 0;
    const HANDLE_COUNT: usize = 2;

    let mut information = [0u32; 14];
    // SAFETY: the information has the size that the call gets.
    let status = unsafe {
        NtQueryObject(
            handle.as_raw(),
            OBJECT_BASIC_INFORMATION,
            information.as_mut_ptr().cast(),
            size_of_val(&information) as u32,
            ptr::null_mut(),
        )
    };
    status == 0 && information[HANDLE_COUNT] == 1
}

/// The kind of object a handle refers to.
fn type_name(handle: &WinHandle) -> Option<String> {
    const OBJECT_TYPE_INFORMATION: i32 = 2;

    // The information starts with the name, whose characters come later in the same buffer.
    let mut buffer = [0u64; 128];
    // SAFETY: the length is that of the buffer, which is aligned for the structure. On success,
    // the system has filled in a name that points into the buffer.
    unsafe {
        let status = NtQueryObject(
            handle.as_raw(),
            OBJECT_TYPE_INFORMATION,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            ptr::null_mut(),
        );
        if status < 0 {
            return None;
        }
        let name = &*buffer.as_ptr().cast::<UNICODE_STRING>();
        name.Buffer.to_string().ok()
    }
}

/// Whether this is a pipe like those of our channels, and not a file.
fn keeps_messages_apart(handle: &WinHandle) -> bool {
    let mut kind = NAMED_PIPE_MODE::default();
    // SAFETY: `kind` is valid for the call.
    let result = unsafe { GetNamedPipeInfo(handle.as_raw(), Some(&mut kind), None, None, None) };
    result.is_ok() && kind.contains(PIPE_TYPE_MESSAGE)
}

/// Whether every use of a file or pipe makes the caller wait. Also `true` if that isn't known.
fn is_synchronous(handle: &WinHandle) -> bool {
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtQueryInformationFile(
            handle: HANDLE,
            status: *mut [usize; 2],
            information: *mut c_void,
            length: u32,
            class: i32,
        ) -> i32;
    }
    const FILE_MODE_INFORMATION: i32 = 16;
    const FILE_SYNCHRONOUS_IO: u32 = 0x10 | 0x20;

    let mut mode = 0u32;
    // SAFETY: the information is a single number, and the pointers are to values that outlive the
    // call.
    let status = unsafe {
        NtQueryInformationFile(
            handle.as_raw(),
            &mut [0; 2],
            ptr::from_mut(&mut mode).cast(),
            size_of_val(&mode) as u32,
            FILE_MODE_INFORMATION,
        )
    };
    status != 0 || mode & FILE_SYNCHRONOUS_IO != 0
}

/// The two handles that a sandboxed process needs, opened by its launcher.
pub struct Connection {
    broker: File,
    first_channel: File,
}

impl Connection {
    /// Connects to the broker, and to the one-shot server that the sandboxed process talks to.
    pub fn open(broker_name: &str, first_channel: &str) -> io::Result<Self> {
        let first_channel = Uuid::parse_str(first_channel)
            .map_err(|_| io::Error::other("the channel name is not valid"))?;
        Ok(Self {
            broker: open_pipe(broker_name, Default::default())?,
            first_channel: open_pipe(
                make_pipe_name(&first_channel).to_str().unwrap(),
                FILE_FLAG_OVERLAPPED,
            )?,
        })
    }

    /// Tells the broker which process will use this connection. Call this while the process is
    /// still suspended.
    pub fn introduce(&self, process_id: u32) -> io::Result<()> {
        match exchange(&self.broker, INTRODUCE, process_id.into())? {
            0 => Err(io::Error::other("the browser did not accept the process")),
            _ => Ok(()),
        }
    }

    /// The handles to pass to the sandboxed process, for the broker and the channel.
    pub fn handles(&self) -> [RawHandle; 2] {
        [
            self.broker.as_raw_handle(),
            self.first_channel.as_raw_handle(),
        ]
    }
}

fn open_pipe(name: &str, flags: FILE_FLAGS_AND_ATTRIBUTES) -> io::Result<File> {
    const ERROR_PIPE_BUSY: i32 = 231;
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags.0)
            .open(name)
        {
            // Another process connected just before. A new instance follows right away.
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                // SAFETY: the name is a valid string that outlives the call.
                unsafe {
                    let _ = WaitNamedPipeW(&HSTRING::from(name), 1000);
                }
            },
            result => return result,
        }
    }
}

/// Makes this process a sandboxed one, which gets its handles from the broker. The first channel
/// is the only one it can connect to by name.
///
/// Call this before creating any channel.
///
/// # Safety
///
/// The handles must be the ones from [`Connection::handles`], inherited from the launcher, and
/// must not be used for anything else.
pub unsafe fn join(handles: [RawHandle; 2], first_channel: &str) -> io::Result<()> {
    let [broker, channel] = handles;
    let role = Role::Sandboxed {
        broker: Mutex::new(unsafe { File::from_raw_handle(broker) }),
        first_channel: Mutex::new(Some((
            first_channel.to_owned(),
            WinHandle::new(HANDLE(channel)),
        ))),
    };
    ROLE.set(role)
        .map_err(|_| io::Error::other("this process already has a role"))
}
