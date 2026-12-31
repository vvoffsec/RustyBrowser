// Copyright 2016 The Servo Project Developers. See the COPYRIGHT
// file at the top-level directory of this distribution.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.
pub use super::send_queue::{
    for_another_process,
    Waiting, turn_on as never_wait_for_other_processes, waiting_after_last_send,
};
use super::send_queue::{self, TrySendError};
use super::ACCEPT_PAUSE;
use crate::ipc::IpcMessage;
use postcard;
use serde_core;
use thiserror::Error;

pub(super) use WinIpcError as OsError;

use std::{
    cell::RefCell,
    cmp::PartialEq,
    convert::TryInto,
    env,
    ffi::CString,
    fmt, io,
    marker::{PhantomData, Send, Sync},
    mem,
    ops::{Deref, DerefMut, RangeFrom},
    ptr, slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock,
    },
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows::{
    core::{Error as WinError, HRESULT, PCSTR},
    Win32::{
        Foundation::{
            CloseHandle, CompareObjectHandles, DuplicateHandle, GetLastError,
            DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS, DUPLICATE_SAME_ACCESS,
            ERROR_BROKEN_PIPE, ERROR_INVALID_DATA, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING,
            ERROR_MORE_DATA, ERROR_NOT_FOUND, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
            ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, STATUS_PENDING, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            CreateFileA, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED,
            FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_MODE, OPEN_EXISTING,
            PIPE_ACCESS_DUPLEX,
        },
        System::{
            Memory::{
                CreateFileMappingA, MapViewOfFile, UnmapViewOfFile, VirtualQuery,
                FILE_MAP_ALL_ACCESS, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
                MEM_COMMIT, PAGE_READWRITE, SEC_COMMIT,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeA, DisconnectNamedPipe,
                GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PeekNamedPipe,
                PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE,
            },
            Threading::{
                CreateEventA, GetCurrentProcess, OpenProcess, INFINITE,
                PROCESS_DUP_HANDLE,
            },
            IO::{
                CancelIoEx, CreateIoCompletionPort, GetOverlappedResult, GetOverlappedResultEx,
                GetQueuedCompletionStatus, OVERLAPPED,
            },
        },
    },
};

mod aliased_cell;
pub mod broker;

use self::aliased_cell::AliasedCell;

#[derive(Debug, Error)]
pub enum OsTrySelectError {
    #[error("Error in IO: {0}.")]
    IoError(#[from] WinIpcError),
    #[error("No messages were received and no disconnections occurred.")]
    Empty,
}

static CURRENT_PROCESS_ID: LazyLock<u32> = LazyLock::new(std::process::id);
static CURRENT_PROCESS_HANDLE: LazyLock<WinHandle> =
    LazyLock::new(|| WinHandle::new(unsafe { GetCurrentProcess() }));

// Added to overcome build error where Box<OVERLAPPED> was used and
// struct had a trait of #[derive(Debug)].  Adding NoDebug<> overrode the Debug() trait.
// e.g. - NoDebug<Box<OVERLAPPED>>,
struct NoDebug<T>(T);

impl<T> Deref for NoDebug<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for NoDebug<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T> fmt::Debug for NoDebug<T> {
    fn fmt(&self, _f: &mut fmt::Formatter) -> fmt::Result {
        Ok(())
    }
}

static DEBUG_TRACE_ENABLED: LazyLock<bool> =
    LazyLock::new(|| env::var_os("IPC_CHANNEL_WIN_DEBUG_TRACE").is_some());

/// Debug macro to better track what's going on in case of errors.
macro_rules! win32_trace {
    ($($rest:tt)*) => {
        if cfg!(feature = "win32-trace") {
            if *DEBUG_TRACE_ENABLED { println!($($rest)*); }
        }
    }
}

/// When we create the pipe, how big of a write buffer do we specify?
///
/// This is reserved in the nonpaged pool.  The fragment size is the
/// max we can write to the pipe without fragmentation, and the
/// buffer size is what we tell the pipe it is, so we have room
/// for out of band data etc.
const MAX_FRAGMENT_SIZE: usize = 64 * 1024;

/// Size of the pipe's write buffer, with excess room for the header.
const PIPE_BUFFER_SIZE: usize = MAX_FRAGMENT_SIZE + 4 * 1024;

/// Goes into the pipe with large memory, which doesn't count for the size of the pipe. This way,
/// only a few such messages are on their way at a time.
static PADDING: [u8; MAX_FRAGMENT_SIZE / 4] = [0; MAX_FRAGMENT_SIZE / 4];

/// The largest message there can be. The receiver copies it, so there has to be a limit.
const MAX_MESSAGE_SIZE: usize = 1 << 30;

pub fn channel() -> Result<(OsIpcSender, OsIpcReceiver), WinError> {
    let (mut sender, receiver) = if broker::is_sandboxed() {
        let (sender, receiver) = broker::create_unnamed_pair()?;
        (
            OsIpcSender::from_handle(sender),
            OsIpcReceiver::from_handle(receiver),
        )
    } else {
        let pipe_id = make_pipe_id();
        let pipe_name = make_pipe_name(&pipe_id);

        let receiver = OsIpcReceiver::new_named(&pipe_name)?;
        let sender = OsIpcSender::connect_named(&pipe_name)?;
        (sender, receiver)
    };
    sender.receiver_is_here = receiver.is_here.clone();
    receiver
        .is_here
        .store(send_queue::new_receiver_stays_here(), Ordering::Relaxed);
    Ok((sender, receiver))
}

/// Unify the creation of sender and receiver duplex pipes to allow for either to be spawned first.
/// Requires the use of a duplex and therefore lets both sides read and write.
///
/// The pipe keeps messages apart, so that a sender can't damage those of the others.
unsafe fn create_duplex(pipe_name: &CString) -> Result<HANDLE, WinError> {
    CreateFileA(
        PCSTR::from_raw(pipe_name.as_ptr() as *const u8),
        FILE_GENERIC_WRITE.0 | FILE_GENERIC_READ.0,
        FILE_SHARE_MODE(0),
        None, // lpSecurityAttributes
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
        None,
    )
    .or_else(|_| {
        CreateNamedPipeA(
            PCSTR::from_raw(pipe_name.as_ptr() as *const u8),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
            // 1 max instance of this pipe
            1,
            // out/in buffer sizes
            0,
            PIPE_BUFFER_SIZE as u32,
            0, // default timeout for WaitNamedPipe (0 == 50ms as default)
            None,
        )
    })
}

struct MessageHeader {
    data_len: u32,
    oob_len: u32,
}

impl MessageHeader {
    fn total_message_bytes_needed(&self) -> usize {
        mem::size_of::<MessageHeader>() + self.data_len as usize + self.oob_len as usize
    }
}

struct Message<'data> {
    data_len: usize,
    oob_len: usize,
    bytes: &'data [u8],
}

impl<'data> Message<'data> {
    fn from_bytes(bytes: &'data [u8]) -> Option<Message<'data>> {
        if bytes.len() < mem::size_of::<MessageHeader>() {
            return None;
        }

        unsafe {
            let header = &(*(bytes.as_ptr() as *const MessageHeader));
            if bytes.len() < header.total_message_bytes_needed() {
                return None;
            }

            Some(Message {
                data_len: header.data_len as usize,
                oob_len: header.oob_len as usize,
                bytes: &bytes[0..header.total_message_bytes_needed()],
            })
        }
    }

    fn data(&self) -> &[u8] {
        &self.bytes
            [mem::size_of::<MessageHeader>()..(mem::size_of::<MessageHeader>() + self.data_len)]
    }

    fn oob_bytes(&self) -> &[u8] {
        &self.bytes[(mem::size_of::<MessageHeader>() + self.data_len)..]
    }

    /// `None` if the message is not valid.
    fn contents(&self) -> Option<IpcMessage> {
        if self.oob_len == 0 {
            return Some(IpcMessage::new(self.data().to_vec(), vec![], vec![]));
        }
        let oob = postcard::from_bytes::<OutOfBandMessage>(self.oob_bytes()).ok()?;
        let (channels, shmems, big_data) = oob.recover_handles().ok()?;
        let channels = channels.into_iter().map(OsOpaqueIpcChannel::new).collect();
        let shmems = shmems
            .into_iter()
            .map(|(handle, length)| OsIpcSharedMemory::from_other_process(handle, length))
            .collect::<Option<_>>()?;
        let data = match big_data {
            Some((handle, length)) => {
                OsIpcSharedMemory::from_other_process(handle, length)?.to_vec()
            },
            None => self.data().to_vec(),
        };
        Some(IpcMessage::new(data, channels, shmems))
    }

    fn size(&self) -> usize {
        mem::size_of::<MessageHeader>() + self.data_len + self.oob_len
    }
}

/// If we have any channel handles or shmem segments, then we'll send an
/// OutOfBandMessage after the data message.
///
/// This includes the receiver's process ID, which the receiver checks to
/// make sure that the message was originally sent to it, and was not sitting
/// in another channel's buffer when that channel got transferred to another
/// process.  On Windows, we duplicate handles on the sender side to a specific
/// receiver.  If the wrong receiver gets it, those handles are not valid.
/// These handles are recovered by the `recover_handles` method.
#[derive(Debug)]
struct OutOfBandMessage {
    target_process_id: u32,
    // With a broker, these are tickets while the message is on its way.
    channel_handles: Vec<u128>,
    shmem_handles: Vec<(u128, u64)>, // handle and size
    /// The data of the message, if it is too large for the pipe.
    big_data_handle: Option<(u128, u64)>, // handle and size
}

/// The handles for channels, shared memory and data that came with a message.
type RecoveredHandles = (
    Vec<WinHandle>,
    Vec<(WinHandle, u64)>,
    Option<(WinHandle, u64)>,
);

impl OutOfBandMessage {
    fn new(target_id: u32) -> OutOfBandMessage {
        OutOfBandMessage {
            target_process_id: target_id,
            channel_handles: vec![],
            shmem_handles: vec![],
            big_data_handle: None,
        }
    }

    fn needs_to_be_sent(&self) -> bool {
        !self.channel_handles.is_empty()
            || !self.shmem_handles.is_empty()
            || self.big_data_handle.is_some()
    }

    /// Turns the handles in the message into handles of the current process.
    fn recover_handles(self) -> Result<RecoveredHandles, WinError> {
        // Without a broker, the sender put them into the target process.
        let target_process = if broker::is_used() {
            WinHandle::invalid()
        } else {
            WinHandle::new(unsafe {
                OpenProcess(PROCESS_DUP_HANDLE, false, self.target_process_id)?
            })
        };
        let recover = |handle| {
            if broker::is_used() {
                return broker::collect(handle);
            }
            let mut new_handle = INVALID_HANDLE_VALUE;
            unsafe {
                DuplicateHandle(
                    target_process.as_raw(),
                    number_to_handle(handle),
                    GetCurrentProcess(),
                    &mut new_handle,
                    0,
                    false,
                    // The sender's copy would keep the channel open forever.
                    DUPLICATE_SAME_ACCESS | DUPLICATE_CLOSE_SOURCE,
                )?;
            }
            Ok(WinHandle::new(new_handle))
        };
        let recover_with_size = |(handle, size)| Ok((recover(handle)?, size));
        Ok((
            self.channel_handles
                .into_iter()
                .map(recover)
                .collect::<Result<_, WinError>>()?,
            self.shmem_handles
                .into_iter()
                .map(recover_with_size)
                .collect::<Result<_, WinError>>()?,
            self.big_data_handle.map(recover_with_size).transpose()?,
        ))
    }
}

fn handle_to_number(mut handle: WinHandle) -> u128 {
    handle.take_raw().0 as usize as u128
}

fn number_to_handle(number: u128) -> HANDLE {
    HANDLE(number as usize as _)
}

/// Prepares a handle for a message: gives it to the broker, or else to the target process.
fn export_handle(handle: WinHandle, target_process: &WinHandle) -> Result<u128, WinError> {
    if broker::is_used() {
        broker::deposit(handle)
    } else {
        move_handle_to_process(handle, target_process).map(handle_to_number)
    }
}

impl serde_core::Serialize for OutOfBandMessage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde_core::Serializer,
    {
        (
            self.target_process_id,
            &self.channel_handles,
            &self.shmem_handles,
            &self.big_data_handle,
        )
            .serialize(serializer)
    }
}

impl<'de> serde_core::Deserialize<'de> for OutOfBandMessage {
    fn deserialize<D>(deserializer: D) -> Result<OutOfBandMessage, D::Error>
    where
        D: serde_core::Deserializer<'de>,
    {
        let (target_process_id, channel_handles, shmem_handles, big_data_handle) =
            serde_core::Deserialize::deserialize(deserializer)?;
        Ok(OutOfBandMessage {
            target_process_id,
            channel_handles,
            shmem_handles,
            big_data_handle,
        })
    }
}

fn make_pipe_id() -> Uuid {
    Uuid::new_v4()
}

fn make_pipe_name(pipe_id: &Uuid) -> CString {
    CString::new(format!("\\\\.\\pipe\\rust-ipc-{}", pipe_id)).unwrap()
}

/// Duplicate a given handle from this process to the target one, passing the
/// given flags to DuplicateHandle.
///
/// Unlike win32 DuplicateHandle, this will preserve INVALID_HANDLE_VALUE (which is
/// also the pseudohandle for the current process).
fn dup_handle_to_process_with_flags(
    handle: &WinHandle,
    other_process: &WinHandle,
    flags: DUPLICATE_HANDLE_OPTIONS,
) -> Result<WinHandle, WinError> {
    if !handle.is_valid() {
        return Ok(WinHandle::invalid());
    }

    unsafe {
        let mut new_handle: HANDLE = INVALID_HANDLE_VALUE;
        DuplicateHandle(
            CURRENT_PROCESS_HANDLE.as_raw(),
            handle.as_raw(),
            other_process.as_raw(),
            &mut new_handle,
            0,
            false,
            flags,
        )
        .map(|()| WinHandle::new(new_handle))
    }
}

/// Duplicate a handle in the current process.
fn dup_handle(handle: &WinHandle) -> Result<WinHandle, WinError> {
    dup_handle_to_process(handle, &WinHandle::new(CURRENT_PROCESS_HANDLE.as_raw()))
}

/// Duplicate a handle to the target process.
fn dup_handle_to_process(
    handle: &WinHandle,
    other_process: &WinHandle,
) -> Result<WinHandle, WinError> {
    dup_handle_to_process_with_flags(handle, other_process, DUPLICATE_SAME_ACCESS)
}

/// Duplicate a handle to the target process, closing the source handle.
fn move_handle_to_process(
    handle: WinHandle,
    other_process: &WinHandle,
) -> Result<WinHandle, WinError> {
    let result = dup_handle_to_process_with_flags(
        &handle,
        other_process,
        DUPLICATE_CLOSE_SOURCE | DUPLICATE_SAME_ACCESS,
    );
    // Since the handle was moved to another process, the original is no longer valid;
    // so we probably shouldn't try to close it explicitly?
    mem::forget(handle);
    result
}

#[derive(Debug)]
struct WinHandle {
    handle: HANDLE,
}

unsafe impl Send for WinHandle {}
unsafe impl Sync for WinHandle {}

impl Drop for WinHandle {
    fn drop(&mut self) {
        unsafe {
            if self.is_valid() {
                let result = CloseHandle(self.handle);
                assert!(result.is_ok() || thread::panicking());
            }
        }
    }
}

impl Default for WinHandle {
    fn default() -> WinHandle {
        WinHandle {
            handle: INVALID_HANDLE_VALUE,
        }
    }
}

impl PartialEq for WinHandle {
    fn eq(&self, other: &WinHandle) -> bool {
        unsafe { CompareObjectHandles(self.handle, other.handle).into() }
    }
}

impl WinHandle {
    fn new(handle: HANDLE) -> WinHandle {
        WinHandle { handle }
    }

    fn invalid() -> WinHandle {
        WinHandle {
            handle: INVALID_HANDLE_VALUE,
        }
    }

    fn is_valid(&self) -> bool {
        self.handle != INVALID_HANDLE_VALUE
    }

    fn as_raw(&self) -> HANDLE {
        self.handle
    }

    fn take_raw(&mut self) -> HANDLE {
        mem::replace(&mut self.handle, INVALID_HANDLE_VALUE)
    }

    fn take(&mut self) -> WinHandle {
        WinHandle::new(self.take_raw())
    }
}

/// Helper struct for all data being aliased by the kernel during async reads.
#[derive(Debug)]
struct AsyncData {
    /// File handle of the pipe on which the async operation is performed.
    handle: WinHandle,

    /// Meta-data for this async read operation, filled by the kernel.
    ///
    /// This must be on the heap, in order for its memory location --
    /// which is registered in the kernel during an async read --
    /// to remain stable even when the enclosing structure is passed around.
    ov: NoDebug<Box<Overlapped>>,

    /// Buffer for the kernel to store the results of the async read operation.
    ///
    /// The vector provided here needs to have some allocated yet unused space,
    /// i.e. `capacity()` needs to be larger than `len()`.
    /// If part of the vector is already filled, that is left in place;
    /// the new data will only be written to the unused space.
    buf: Vec<u8>,
}

#[repr(transparent)]
struct Overlapped(OVERLAPPED);

impl Drop for Overlapped {
    fn drop(&mut self) {
        unsafe {
            if !self.0.hEvent.is_invalid() {
                let result = CloseHandle(self.0.hEvent);
                assert!(result.is_ok() || thread::panicking());
            }
        }
    }
}

impl Overlapped {
    fn new(ov: OVERLAPPED) -> Self {
        Self(ov)
    }
}

impl Deref for Overlapped {
    type Target = OVERLAPPED;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Overlapped {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Main object keeping track of a receive handle and its associated state.
///
/// Implements blocking/nonblocking reads of messages from the handle.
#[derive(Debug)]
struct MessageReader {
    /// The pipe read handle.
    ///
    /// Note: this is only set while no async read operation
    /// is currently in progress with the kernel.
    /// When an async read is in progress,
    /// it is moved into the `async` sub-structure (see below)
    /// along with the other fields used for the async operation,
    /// to make sure they all stay in sync,
    /// and nothing else can meddle with the the pipe
    /// until the operation is completed.
    handle: WinHandle,

    /// Buffer for outstanding data, that has been received but not yet processed.
    ///
    /// Note: just like `handle` above,
    /// this is only set while no async read is in progress.
    /// When an async read is in progress,
    /// the receive buffer is aliased by the kernel;
    /// so we need to temporarily move it into an `AliasedCell`,
    /// thus making it inaccessible from safe code --
    /// see `async` below.
    /// We only move it back once the kernel signals completion of the async read.
    read_buf: Vec<u8>,

    /// Data used by the kernel during an async read operation.
    ///
    /// Note: Since this field only has a value
    /// when an async read operation is in progress
    /// (i.e. has been issued to the system, and not completed yet),
    /// this also serves as an indicator of the latter.
    ///
    /// WARNING: As the kernel holds mutable aliases of this data
    /// while an async read is in progress,
    /// it is crucial that it is never accessed in user space
    /// from the moment we issue an async read in `start_read()`,
    /// until the moment we process the event
    /// signalling completion of the async read in `notify_completion()`.
    ///
    /// Since Rust's type system is not aware of the kernel aliases,
    /// the compiler cannot guarantee exclusive access the way it normally would,
    /// i.e. any access to this value is inherently unsafe!
    /// We thus wrap it in an `AliasedCell`,
    /// making sure the data is only accessible from code marked `unsafe`;
    /// and only move it out when the kernel signals that the async read is done.
    r#async: Option<AliasedCell<AsyncData>>,

    /// Token identifying the reader/receiver within an `OsIpcReceiverSet`.
    ///
    /// This is returned to callers of `OsIpcReceiverSet.add()` and `OsIpcReceiverSet.select()`.
    ///
    /// `None` if this `MessageReader` is not part of any set.
    entry_id: Option<u64>,

    /// Whether the next data is the rest of a message that is too large.
    is_skipping: bool,
}

// We need to explicitly declare this, because of the raw pointer
// contained in the `OVERLAPPED` structure.
//
// Note: the `Send` claim is only really fulfilled
// as long as nothing can ever alias the aforementioned raw pointer.
// As explained in the documentation of the `async` field,
// this is a tricky condition (because of kernel aliasing),
// which we however need to uphold regardless of the `Send` property --
// so claiming `Send` should not introduce any additional issues.
unsafe impl Send for OsIpcReceiver {}

impl Drop for MessageReader {
    fn drop(&mut self) {
        // Before dropping the `ov` structure and read buffer,
        // make sure the kernel won't do any more async updates to them!
        self.cancel_io();
    }
}

impl MessageReader {
    fn new(handle: WinHandle) -> MessageReader {
        MessageReader {
            handle,
            read_buf: Vec::new(),
            r#async: None,
            entry_id: None,
            is_skipping: false,
        }
    }

    fn take(&mut self) -> MessageReader {
        // This is currently somewhat inefficient,
        // because of the initialisation of things that won't be used.
        // Moving the data items of `MessageReader` into an enum will fix this,
        // as that way we will be able to just define a data-less `Invalid` case.
        mem::replace(self, MessageReader::new(WinHandle::invalid()))
    }

    /// Request the kernel to cancel a pending async I/O operation on this reader.
    ///
    /// Note that this only schedules the cancel request;
    /// but doesn't guarantee that the operation is done
    /// (and the buffers are no longer used by the kernel)
    /// before this method returns.
    ///
    /// A caller that wants to ensure the operation is really done,
    /// will need to wait using `fetch_async_result()`.
    /// (Or `fetch_iocp_result()` for readers in a set.)
    ///
    /// That is also necessary if the operation was already done,
    /// because it may have received a message.
    fn issue_async_cancel(&mut self) {
        unsafe {
            let result = CancelIoEx(
                self.r#async.as_ref().unwrap().alias().handle.as_raw(),
                self.r#async
                    .as_ref()
                    .map(|a| std::ptr::addr_of!(a.alias().ov.0.deref().0)),
            );

            if let Err(error) = result {
                // A cancel operation is not expected to fail.
                // If it does, callers are not prepared for that -- so we have to bail.
                //
                // Note that we should never ignore a failed cancel,
                // since that would affect further operations;
                // and the caller definitely must not free the aliased data in that case!
                //
                // The exception is `ERROR_NOT_FOUND`:
                // the operation completed just before.
                // The `async` data stays in place,
                // so that the caller gets the result like any other.
                assert!(error.code() == ERROR_NOT_FOUND.to_hresult());
            }
        }
    }

    fn cancel_io(&mut self) {
        if self.r#async.is_some() {
            // This doesn't work for readers in a receiver set.
            // (`fetch_async_result()` would hang indefinitely.)
            // Receiver sets have to handle cancellation specially,
            // and make sure they always do that *before* dropping readers.
            assert!(self.entry_id.is_none());

            self.issue_async_cancel();

            // If there is an operation still in flight, wait for it to complete.
            //
            // This will usually fail with `ERROR_OPERATION_ABORTED`;
            // but it could also return success, or some other error,
            // if the operation actually completed in the mean time.
            // We don't really care either way --
            // we just want to be certain there is no operation in flight any more.
            // A message that was received stays in `read_buf` for the next call.
            let _ = self.fetch_async_result(BlockingMode::Blocking);
        }
    }

    /// Kick off an asynchronous read.
    ///
    /// When an async read is started successfully,
    /// the receive buffer is moved out of `read_buf`
    /// into the `AliasedCell<>` in `async`,
    /// thus making it inaccessible from safe code;
    /// it will only be moved back in `notify_completion()`.
    /// (See documentation of the `read_buf` and `async` fields.)
    fn start_read(&mut self) -> Result<(), WinIpcError> {
        // Nothing needs to be done if an async read operation is already in progress.
        if self.r#async.is_some() {
            return Ok(());
        }

        win32_trace!("[$ {:?}] start_read", self.handle);

        // A read has to have space for the whole message.
        self.read_buf.reserve(PIPE_BUFFER_SIZE);

        unsafe {
            // Temporarily extend the vector to span its entire capacity,
            // so we can safely sub-slice it for the actual read.
            let buf_len = self.read_buf.len();
            let buf_cap = self.read_buf.capacity();
            self.read_buf.set_len(buf_cap);

            // issue the read to the buffer, at the current length offset
            self.r#async = Some(AliasedCell::new(AsyncData {
                handle: self.handle.take(),
                ov: NoDebug(Box::new({
                    let mut overlapped: OVERLAPPED = mem::zeroed();
                    // Create a manually reset event. The documentation for GetOverlappedResultEx
                    // states you must do this in the remarks section.
                    overlapped.hEvent = CreateEventA(None, true, false, None)?;
                    if self.entry_id.is_none() {
                        // With the lowest bit, the read is not reported to a completion port.
                        // The process that the pipe comes from could have set one.
                        overlapped.hEvent = HANDLE((overlapped.hEvent.0 as usize | 1) as _);
                    }
                    Overlapped::new(overlapped)
                })),
                buf: std::mem::take(&mut self.read_buf),
            }));
            let result = {
                let async_data = self.r#async.as_mut().unwrap().alias_mut();
                let remaining_buf = &mut async_data.buf[buf_len..];
                ReadFile(
                    async_data.handle.as_raw(),
                    Some(remaining_buf),
                    None,
                    Some(&mut ***async_data.ov.deref_mut()),
                )
            };

            // Reset the vector to only expose the already filled part.
            //
            // This means that the async read
            // will actually fill memory beyond the exposed part of the vector.
            // While this use of a vector is officially sanctioned for such cases,
            // it still feel rather icky to me...
            //
            // On the other hand, this way we make sure
            // the buffer never appears to have more valid data
            // than what is actually present,
            // which could pose a potential danger in its own right.
            // Also, it avoids the need to keep a separate state variable --
            // which would bear some risk of getting out of sync.
            self.r#async
                .as_mut()
                .unwrap()
                .alias_mut()
                .buf
                .set_len(buf_len);

            match result.as_ref().map_err(|e| e.code()) {
                // Normally, for an async operation, a call like
                // `ReadFile` would return `false`, and the error code
                // would be `ERROR_IO_PENDING`.  But in some situations,
                // `ReadFile` can complete synchronously (returns `true`).
                // Even if it does, a notification that the IO completed
                // is still sent to the IO completion port that this
                // handle is part of, meaning that we don't have to do any
                // special handling for sync-completed operations.
                Ok(_) => Ok(()),
                Err(err) => {
                    // A read that got a part of a message completes like others.
                    if err == ERROR_IO_PENDING.to_hresult() || err == ERROR_MORE_DATA.to_hresult() {
                        Ok(())
                    } else if err == ERROR_BROKEN_PIPE.to_hresult() {
                        win32_trace!("[$ {:?}] BROKEN_PIPE straight from ReadFile", self.handle);

                        let async_data = self.r#async.take().unwrap().into_inner();
                        self.handle = async_data.handle;
                        self.read_buf = async_data.buf;

                        Err(WinIpcError::ChannelClosed)
                    } else {
                        let async_data = self.r#async.take().unwrap().into_inner();
                        self.handle = async_data.handle;
                        self.read_buf = async_data.buf;

                        result.map_err(|e| e.into())
                    }
                },
            }
        }
    }

    /// Called when we receive an IO Completion Packet for this handle.
    ///
    /// During its course, this method moves `async.buf` back into `read_buf`,
    /// thus making it accessible from normal code again;
    /// so `get_message()` can extract the received messages from the buffer.
    ///
    /// Invoking this is unsafe, since calling it in error
    /// while an async read is actually still in progress in the kernel
    /// would have catastrophic effects,
    /// as the `async` data is still mutably aliased by the kernel in that case!
    /// (See documentation of the `async` field.)
    ///
    /// Also, this method relies on `async` actually having valid data,
    /// i.e. nothing should modify its constituent fields
    /// between receiving the completion notification from the kernel
    /// and invoking this method.
    unsafe fn notify_completion(
        &mut self,
        io_result: Result<(), WinError>,
    ) -> Result<(), WinIpcError> {
        win32_trace!(
            "[$ {:?}] notify_completion",
            self.r#async.as_ref().unwrap().alias().handle
        );

        // Regardless whether the kernel reported success or error,
        // it doesn't have an async read operation in flight at this point anymore.
        // (And it's safe again to access the `async` data.)
        let async_data = self.r#async.take().unwrap().into_inner();
        self.handle = async_data.handle;
        let ov = async_data.ov;
        self.read_buf = async_data.buf;

        match io_result {
            Ok(()) if self.is_skipping => {
                self.is_skipping = false;
                return Ok(());
            },
            Ok(()) => {},
            Err(err) => {
                if err.code() == ERROR_MORE_DATA.to_hresult() {
                    // No sender of ours writes messages this large.
                    self.is_skipping = true;
                    return Ok(());
                }
                if err.code() == ERROR_BROKEN_PIPE.to_hresult() {
                    // Remote end closed the channel.
                    return Err(WinIpcError::ChannelClosed);
                }
                return Err(err.into());
            },
        }

        let nbytes = ov.InternalHigh as u32;
        let offset = ov.Anonymous.Anonymous.Offset;

        assert!(offset == 0);

        let new_size = self.read_buf.len() + nbytes as usize;
        win32_trace!(
            "nbytes: {}, offset {}, buf len {}->{}, capacity {}",
            nbytes,
            offset,
            self.read_buf.len(),
            new_size,
            self.read_buf.capacity()
        );
        assert!(new_size <= self.read_buf.capacity());
        self.read_buf.set_len(new_size);

        Ok(())
    }

    /// Attempt to conclude an already issued async read operation.
    ///
    /// If successful, the result will be ready for picking up by `get_message()`.
    ///
    /// (`get_message()` might still yield nothing though,
    /// in case only part of the message was received in this read,
    /// and further read operations are necessary to get the rest.)
    ///
    /// In non-blocking mode, this may return with `WinError:NoData`,
    /// while the async operation remains in flight.
    /// The read buffer remains unavailable in that case,
    /// since it's still aliased by the kernel.
    /// (And there is nothing new to pick up anyway.)
    /// It will only become available again
    /// when `fetch_async_result()` returns successfully upon retry.
    /// (Or the async read is aborted with `cancel_io()`.)
    fn fetch_async_result(&mut self, blocking_mode: BlockingMode) -> Result<(), WinIpcError> {
        unsafe {
            // Get the overlapped result, blocking if we need to.
            let mut nbytes: u32 = 0;
            let timeout = match blocking_mode {
                BlockingMode::Blocking => INFINITE,
                BlockingMode::Nonblocking => 0,
                BlockingMode::Timeout(duration) => {
                    duration.as_millis().try_into().unwrap_or(INFINITE)
                },
            };
            let result = GetOverlappedResultEx(
                self.r#async.as_ref().unwrap().alias().handle.as_raw(),
                &***self.r#async.as_mut().unwrap().alias_mut().ov.deref(),
                &mut nbytes,
                timeout,
                false,
            );
            // The event stays as it is, because each read has its own. If the read completes just after
            // the time was up, `cancel_io()` still waits for it.
            let io_result = if result.is_err() {
                let err = GetLastError();
                if blocking_mode != BlockingMode::Blocking && err == ERROR_IO_INCOMPLETE {
                    // Async read hasn't completed yet.
                    // Inform the caller, while keeping the read in flight.
                    return Err(WinIpcError::NoData);
                }
                // Timeout has elapsed, so we must cancel the read operation before proceeding
                if err.0 == WAIT_TIMEOUT.0 {
                    self.cancel_io();
                    return Err(WinIpcError::NoData);
                }
                // We pass err through to notify_completion so
                // that it can handle other errors.
                Err(WinError::new(err.to_hresult(), ""))
            } else {
                Ok(())
            };

            // Notify that the read completed, which will update the
            // read pointers
            self.notify_completion(io_result)
        }
    }

    /// The next message that was read. Skips those that are not valid, because there may be other
    /// senders.
    fn get_message(&mut self) -> Option<IpcMessage> {
        // Never touch the buffer while it's still mutably aliased by the kernel!
        if self.r#async.is_some() {
            return None;
        }

        while let Some(message) = Message::from_bytes(&self.read_buf) {
            let size = message.size();
            let contents = message.contents();

            // If the only valid bytes in the buffer are what we just
            // consumed, then just set the vector's length to 0.  This
            // avoids reallocations as in the drain() case, and is
            // a significant speedup.
            if self.read_buf.len() == size {
                self.read_buf.clear();
            } else {
                self.read_buf.drain(0..size);
            }

            if contents.is_some() {
                return contents;
            }
        }

        // Reads only get whole messages, so this is not the start of one.
        self.read_buf.clear();
        None
    }

    fn add_to_iocp(&mut self, iocp: &WinHandle, entry_id: u64) -> Result<(), WinIpcError> {
        unsafe {
            assert!(self.entry_id.is_none());

            let completion_key = self.handle.as_raw().0;
            CreateIoCompletionPort(
                self.handle.as_raw(),
                Some(iocp.as_raw()),
                completion_key as usize,
                0,
            )?;
        }

        self.entry_id = Some(entry_id);

        // The readers in the IOCP need to have async reads in flight,
        // so they can actually get completion events --
        // otherwise, a subsequent `select()` call would just hang indefinitely.
        self.start_read()
    }

    /// Get raw handle of the receive port.
    ///
    /// This is only for debug tracing purposes, and must not be used for anything else.
    fn get_raw_handle(&self) -> HANDLE {
        self.handle.as_raw()
    }
}

/// A write to a pipe, which the kernel completes when there is space.
struct PendingWrite {
    handle: Arc<WinHandle>,
    ov: *mut Overlapped,
    bytes: Vec<u8>,
}

// SAFETY: nothing else has the pointer, except for the kernel.
unsafe impl Send for PendingWrite {}

impl PendingWrite {
    fn start(handle: Arc<WinHandle>, bytes: Vec<u8>) -> Result<PendingWrite, WinError> {
        // SAFETY: both the structure and the data stay in place until the write is complete.
        unsafe {
            let mut ov: OVERLAPPED = mem::zeroed();
            // With the lowest bit, the write is not reported to a completion port, because
            // another process that has the same pipe could have set one.
            let event = CreateEventA(None, true, false, None)?;
            ov.hEvent = HANDLE((event.0 as usize | 1) as _);
            let mut ov = Box::new(Overlapped::new(ov));
            match WriteFile(handle.as_raw(), Some(&bytes), None, Some(&mut ov.0)) {
                Err(error) if error.code() != ERROR_IO_PENDING.to_hresult() => Err(error),
                _ => Ok(PendingWrite {
                    handle,
                    ov: Box::into_raw(ov),
                    bytes,
                }),
            }
        }
    }

    /// How much was written, or `ERROR_IO_INCOMPLETE` if it is not complete yet.
    fn result(&self, wait: bool) -> Result<usize, WinError> {
        let mut written = 0;
        // SAFETY: the structure belongs to a write with this handle.
        unsafe {
            GetOverlappedResult(self.handle.as_raw(), &(*self.ov).0, &mut written, wait)?;
        }
        Ok(written as usize)
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        // SAFETY: the kernel doesn't use the structure anymore once the write is complete.
        unsafe {
            if ptr::addr_of!((*self.ov).0.Internal).read_volatile() == STATUS_PENDING.0 as usize {
                let _ = CancelIoEx(self.handle.as_raw(), Some(&(*self.ov).0));
                let _ = self.result(true);
            }
            drop(Box::from_raw(self.ov));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum BlockingMode {
    Blocking,
    Nonblocking,
    Timeout(Duration),
}

#[derive(Debug)]
pub struct OsIpcReceiver {
    /// The receive handle and its associated state.
    ///
    /// We can't just deal with raw handles like in the other platform back-ends,
    /// since this implementation -- using plain pipes with no native packet handling --
    /// requires keeping track of various bits of receiver state,
    /// which must not be separated from the handle itself.
    ///
    /// Note: Inner mutability is necessary,
    /// since the `consume()` method needs to move out the reader
    /// despite only getting a shared reference to `self`.
    reader: RefCell<MessageReader>,

    /// Tells the sender from the same `channel` call whether this is still in the same process.
    is_here: Arc<AtomicBool>,
}

impl PartialEq for OsIpcReceiver {
    fn eq(&self, other: &OsIpcReceiver) -> bool {
        self.reader.borrow().handle == other.reader.borrow().handle
    }
}

impl OsIpcReceiver {
    fn from_handle(handle: WinHandle) -> OsIpcReceiver {
        OsIpcReceiver {
            reader: RefCell::new(MessageReader::new(handle)),
            is_here: Arc::default(),
        }
    }

    fn new_named(pipe_name: &CString) -> Result<OsIpcReceiver, WinError> {
        unsafe {
            // create the pipe server
            let handle = create_duplex(pipe_name)?;

            Ok(OsIpcReceiver::from_handle(WinHandle::new(handle)))
        }
    }

    fn prepare_for_transfer(&self) -> Result<bool, WinError> {
        let mut reader = self.reader.borrow_mut();
        // cancel any outstanding IO request
        reader.cancel_io();
        // this is only okay if we have nothing in the read buf
        Ok(reader.read_buf.is_empty())
    }

    pub fn consume(&self) -> OsIpcReceiver {
        let mut reader = self.reader.borrow_mut();
        assert!(reader.r#async.is_none());
        OsIpcReceiver {
            is_here: self.is_here.clone(),
            ..OsIpcReceiver::from_handle(reader.handle.take())
        }
    }

    // This is only used for recv/try_recv/try_recv_timeout.  When this is added to an IpcReceiverSet, then
    // the implementation in select() is used.  It does much the same thing, but across multiple
    // channels.
    fn receive_message(&self, blocking_mode: BlockingMode) -> Result<IpcMessage, WinIpcError> {
        let mut reader = self.reader.borrow_mut();
        assert!(
            reader.entry_id.is_none(),
            "receive_message is only valid before this OsIpcReceiver was added to a Set"
        );
        let start = Instant::now();
        // This function loops, because a message may turn out not to be valid.
        loop {
            // First, try to fetch a message, in case we have one pending
            // in the reader's receive buffer
            if let Some(ipc_message) = reader.get_message() {
                return Ok(ipc_message);
            }

            // Then, issue a read if we don't have one already in flight.
            reader.start_read()?;

            // Attempt to complete the read.
            //
            // May return `WinError::NoData` in non-blocking mode.
            // The async read remains in flight in that case;
            // and another attempt at getting a result
            // can be done the next time we are called.
            reader.fetch_async_result(match blocking_mode {
                BlockingMode::Timeout(duration) => {
                    BlockingMode::Timeout(duration.saturating_sub(start.elapsed()))
                },
                mode => mode,
            })?;
        }
    }

    pub fn recv(&self) -> Result<IpcMessage, WinIpcError> {
        win32_trace!("recv");
        self.receive_message(BlockingMode::Blocking)
    }

    pub fn try_recv(&self) -> Result<IpcMessage, WinIpcError> {
        win32_trace!("try_recv");
        self.receive_message(BlockingMode::Nonblocking)
    }

    pub fn try_recv_timeout(&self, duration: Duration) -> Result<IpcMessage, WinIpcError> {
        win32_trace!("try_recv_timeout");
        self.receive_message(BlockingMode::Timeout(duration))
    }

    /// Do a pipe connect.
    ///
    /// Only used for one-shot servers.
    fn accept(&self, mut keep_waiting: impl FnMut() -> bool) -> Result<(), WinError> {
        unsafe {
            let reader_borrow = self.reader.borrow();
            let handle = &reader_borrow.handle;
            // Boxing this to get a stable address is not strictly necesssary here,
            // since we are not moving the local variable around -- but better safe than sorry...
            let mut ov = AliasedCell::new(Box::new(mem::zeroed::<OVERLAPPED>()));
            let result = ConnectNamedPipe(handle.as_raw(), Some(ov.alias_mut().deref_mut()));

            // we should always get false with async IO
            assert!(result.is_err());
            let result = match GetLastError() {
                // did we successfully connect? (it's reported as an error [ok==false])
                ERROR_PIPE_CONNECTED => {
                    win32_trace!("[$ {:?}] accept (PIPE_CONNECTED)", handle.as_raw());
                    Ok(())
                },

                // This is a weird one -- if we create a named pipe (like we do
                // in new() ), the client connects, sends data, then drops its handle,
                // a Connect here will get ERROR_NO_DATA -- but there may be data in
                // the pipe that we'll be able to read.  So we need to go do some reads
                // like normal and wait until ReadFile gives us ERROR_NO_DATA.
                ERROR_NO_DATA => {
                    win32_trace!("[$ {:?}] accept (ERROR_NO_DATA)", handle.as_raw());
                    Ok(())
                },

                // the connect is pending; wait for it to complete
                ERROR_IO_PENDING => {
                    let mut nbytes: u32 = 0;
                    loop {
                        let result = GetOverlappedResultEx(
                            handle.as_raw(),
                            ov.alias_mut().deref_mut(),
                            &mut nbytes,
                            ACCEPT_PAUSE.as_millis() as u32,
                            false,
                        );
                        match result {
                            Err(error) if error.code() == HRESULT::from_win32(WAIT_TIMEOUT.0) => {
                                if !keep_waiting() {
                                    // The kernel still uses `ov`, until the result says that this
                                    // was canceled.
                                    let _ = CancelIoEx(
                                        handle.as_raw(),
                                        Some(&**ov.alias_mut() as *const _),
                                    );
                                }
                            },
                            result => break result,
                        }
                    }
                },

                // Anything else signifies some actual I/O error.
                err => {
                    win32_trace!("[$ {:?}] accept error -> {:?}", handle.as_raw(), err);
                    Err(WinError::new(err.to_hresult(), "ConnectNamedPipe"))
                },
            };

            ov.into_inner();
            result
        }
    }
}

#[derive(Clone, Debug)]
pub struct OsIpcSender {
    handle: Arc<WinHandle>,
    receiver_is_here: Arc<AtomicBool>,
}

impl OsIpcSender {
    pub fn connect(name: String) -> Result<OsIpcSender, WinError> {
        if let Some(channel) = broker::take_first_channel(&name) {
            return channel.map(OsIpcSender::from_handle);
        }
        let pipe_name = make_pipe_name(&Uuid::parse_str(&name).unwrap());
        OsIpcSender::connect_named(&pipe_name)
    }

    pub fn get_max_fragment_size() -> usize {
        MAX_FRAGMENT_SIZE
    }

    fn from_handle(handle: WinHandle) -> OsIpcSender {
        OsIpcSender {
            handle: Arc::new(handle),
            receiver_is_here: Arc::default(),
        }
    }

    /// Connect to a pipe server.
    fn connect_named(pipe_name: &CString) -> Result<OsIpcSender, WinError> {
        unsafe {
            let handle = create_duplex(pipe_name)?;

            win32_trace!("[c {:?}] connect_to_server success", handle);

            Ok(OsIpcSender::from_handle(WinHandle::new(handle)))
        }
    }

    fn get_pipe_server_process_id(&self) -> Result<u32, WinError> {
        unsafe {
            let mut server_pid = 0;
            GetNamedPipeServerProcessId(self.handle.as_raw(), &mut server_pid).map(|()| server_pid)
        }
    }

    fn get_pipe_server_process_handle_and_pid(&self) -> Result<(WinHandle, u32), WinError> {
        unsafe {
            let server_pid = self.get_pipe_server_process_id()?;
            if server_pid == *CURRENT_PROCESS_ID {
                return Ok((WinHandle::new(CURRENT_PROCESS_HANDLE.as_raw()), server_pid));
            }

            let raw_handle = OpenProcess(PROCESS_DUP_HANDLE, false, server_pid)?;

            Ok((WinHandle::new(raw_handle), server_pid))
        }
    }

    pub fn send(
        &self,
        data: &[u8],
        ports: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
    ) -> Result<(), WinIpcError> {
        let message = OutgoingMessage::new(self, data, ports, shared_memory_regions)?;
        send_queue::send(self, message)
    }

    /// Sends a message, and waits while there is no space for it.
    pub(super) fn send_and_wait(&self, message: OutgoingMessage) -> Result<(), WinIpcError> {
        match self.write(message, true) {
            Ok(()) => Ok(()),
            Err(TrySendError::Failed(error)) => Err(error),
            Err(TrySendError::Full(_)) => Err(WinIpcError::GivenUp),
        }
    }

    /// Sends a message if there is space for it. Otherwise, the write stays with the message, and
    /// may still complete.
    pub(super) fn try_send<'a>(
        &self,
        message: OutgoingMessage<'a>,
    ) -> Result<(), TrySendError<OutgoingMessage<'a>, WinIpcError>> {
        self.write(message, false)
    }

    fn write<'a>(
        &self,
        mut message: OutgoingMessage<'a>,
        wait: bool,
    ) -> Result<(), TrySendError<OutgoingMessage<'a>, WinIpcError>> {
        loop {
            let mut write = match message.write.take() {
                Some(write) => write,
                None => PendingWrite::start(self.handle.clone(), mem::take(&mut message.bytes))
                    .map_err(|error| TrySendError::Failed(error.into()))?,
            };
            match write.result(wait) {
                Ok(written) if written == write.bytes.len() => {
                    // The handles are the receiver's now.
                    message.tickets.clear();
                    return Ok(());
                },
                Err(error) if error.code() == ERROR_IO_INCOMPLETE.to_hresult() => {
                    message.write = Some(write);
                    return Err(TrySendError::Full(message));
                },
                // Nothing was written. Either a process that has the same pipe changed its mode,
                // or the thread that started the write has ended, which cancels it.
                Ok(0) => {},
                Err(error) if error.code() == ERROR_OPERATION_ABORTED.to_hresult() => {},
                Ok(_) => return Err(TrySendError::Failed(WinIpcError::GivenUp)),
                Err(error) => return Err(TrySendError::Failed(error.into())),
            }
            message.bytes = mem::take(&mut write.bytes);
            if !wait {
                return Err(TrySendError::Full(message));
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// A number for this channel, which the clones of a sender have in common.
    pub(super) fn channel_id(&self) -> Result<u64, WinIpcError> {
        Ok(Arc::as_ptr(&self.handle) as u64)
    }

    pub(super) fn receiver_is_here(&self) -> bool {
        self.receiver_is_here.load(Ordering::Relaxed)
    }

    pub(super) fn receiver_is_gone(&self) -> bool {
        // SAFETY: the call gets no pointers.
        unsafe { PeekNamedPipe(self.handle.as_raw(), None, 0, None, None, None).is_err() }
    }
}

/// A message on its way to a pipe.
pub struct OutgoingMessage<'a> {
    /// What to write. Empty while there is a `write`, which has it then.
    bytes: Vec<u8>,
    write: Option<PendingWrite>,
    /// The handles that the broker keeps for this message.
    tickets: Vec<u128>,
    weight: usize,
    /// On other systems, this can borrow the data.
    data: PhantomData<&'a [u8]>,
}

impl Drop for OutgoingMessage<'_> {
    fn drop(&mut self) {
        // The message wasn't sent, so nobody else will collect these.
        for ticket in self.tickets.drain(..) {
            let _ = broker::collect(ticket);
        }
    }
}

impl<'a> OutgoingMessage<'a> {
    fn new(
        sender: &OsIpcSender,
        data: &'a [u8],
        ports: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
    ) -> Result<Self, WinIpcError> {
        if data.len() > MAX_MESSAGE_SIZE {
            return Err(WinIpcError::TooLarge);
        }
        let mut message = Self {
            bytes: vec![],
            write: None,
            tickets: vec![],
            weight: data.len(),
            data: PhantomData,
        };

        let shared: usize = shared_memory_regions
            .iter()
            .map(|region| region.0.length)
            .sum();
        message.weight += shared;
        // Each handle takes less than 32 bytes.
        let is_large = data.len() + 32 * (ports.len() + shared_memory_regions.len() + 1)
            >= PIPE_BUFFER_SIZE - mem::size_of::<MessageHeader>()
            || shared >= MAX_FRAGMENT_SIZE;
        let has_handles = is_large || !shared_memory_regions.is_empty() || !ports.is_empty();
        let (server_h, server_pid) = if has_handles && !broker::is_used() {
            sender.get_pipe_server_process_handle_and_pid()?
        } else {
            (WinHandle::invalid(), 0)
        };
        let mut export = |handle| {
            let number = export_handle(handle, &server_h)?;
            message.weight += send_queue::WEIGHT_OF_CHANNEL;
            if broker::is_used() {
                message.tickets.push(number);
            }
            Ok::<_, WinError>(number)
        };

        let mut oob = OutOfBandMessage::new(server_pid);

        for shmem in &shared_memory_regions {
            // shmem.handle, shmem.length
            let handle = export(dup_handle(&shmem.0.handle)?)?;
            oob.shmem_handles.push((handle, shmem.0.length as u64));
        }

        for port in ports {
            let handle = match port {
                OsIpcChannel::Sender(s) => dup_handle(&s.handle)?,
                OsIpcChannel::Receiver(r) => {
                    if !(r.prepare_for_transfer()?) {
                        panic!("Sending receiver with outstanding partial read buffer, noooooo!  What should even happen?");
                    }
                    r.is_here.store(false, Ordering::Relaxed);
                    r.reader.into_inner().handle.take()
                },
            };
            oob.channel_handles.push(export(handle)?);
        }

        let in_band_data = if is_large {
            // Put the data in shared memory.
            let mut memory = OsIpcSharedMemory::new(data.len().max(1))?;
            // SAFETY: nothing else has this memory yet.
            unsafe { memory.deref_mut()[..data.len()].copy_from_slice(data) };
            let handle = export(dup_handle(&memory.0.handle)?)?;
            oob.big_data_handle = Some((handle, data.len() as u64));
            &PADDING[..]
        } else {
            data
        };

        // If we need to send OOB data, serialize it
        let oob_data = if oob.needs_to_be_sent() {
            postcard::to_allocvec(&oob).map_err(|_| WinIpcError::TooLarge)?
        } else {
            vec![]
        };

        let header = MessageHeader {
            data_len: in_band_data.len() as u32,
            oob_len: oob_data.len() as u32,
        };
        let full_in_band_len = header.total_message_bytes_needed();
        if full_in_band_len > PIPE_BUFFER_SIZE {
            return Err(WinIpcError::TooLarge);
        }
        message.bytes.reserve_exact(full_in_band_len);
        message
            .bytes
            .extend_from_slice(&header.data_len.to_ne_bytes());
        message
            .bytes
            .extend_from_slice(&header.oob_len.to_ne_bytes());
        message.bytes.extend_from_slice(in_band_data);
        message.bytes.extend_from_slice(&oob_data);
        Ok(message)
    }

    /// How much memory and other resources this holds, roughly, in bytes.
    pub(super) fn weight(&self) -> usize {
        self.weight
    }

    pub(super) fn into_owned(mut self) -> OutgoingMessage<'static> {
        OutgoingMessage {
            bytes: mem::take(&mut self.bytes),
            write: self.write.take(),
            tickets: mem::take(&mut self.tickets),
            weight: self.weight,
            data: PhantomData,
        }
    }
}

pub enum OsIpcSelectionResult {
    DataReceived(u64, IpcMessage),
    ChannelClosed(u64),
}

pub struct OsIpcReceiverSet {
    /// Our incrementor, for unique handle IDs.
    incrementor: RangeFrom<u64>,

    /// The IOCP that we select on.
    iocp: WinHandle,

    /// The set of receivers, stored as MessageReaders.
    readers: Vec<MessageReader>,

    /// Readers that got closed before adding them to the set.
    ///
    /// These need to report a "closed" event on the next `select()` call.
    ///
    /// Only the `entry_id` is necessary for that.
    closed_readers: Vec<u64>,
}

impl Drop for OsIpcReceiverSet {
    fn drop(&mut self) {
        // We need to cancel any in-flight read operations before we drop the receivers,
        // since otherwise the receivers' `Drop` implementation would try to cancel them --
        // but the implementation there doesn't work for receivers in a set...
        //
        // A read that has just ended by itself can't be cancelled anymore (`ERROR_NOT_FOUND`),
        // but its completion is still in the queue, like that of the others.
        for reader in &self.readers {
            unsafe {
                let data = reader.r#async.as_ref().unwrap().alias();
                let overlapped = ptr::addr_of!(data.ov.0.deref().0);
                if let Err(error) = CancelIoEx(data.handle.as_raw(), Some(overlapped)) {
                    assert!(error.code() == ERROR_NOT_FOUND.to_hresult());
                }
            }
        }

        // Wait for the completion of every read, thus freeing the associated async data.
        while !self.readers.is_empty() {
            // We unwrap the outer result (can't deal with the IOCP call failing here),
            // but don't care about the actual results of the completed read operations.
            let _ = self.fetch_iocp_result(INFINITE).unwrap();
        }
    }
}

impl OsIpcReceiverSet {
    pub fn new() -> Result<OsIpcReceiverSet, WinError> {
        unsafe {
            let iocp = CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 0)?;

            Ok(OsIpcReceiverSet {
                incrementor: 0..,
                iocp: WinHandle::new(iocp),
                readers: vec![],
                closed_readers: vec![],
            })
        }
    }

    pub fn add(&mut self, receiver: OsIpcReceiver) -> Result<u64, WinIpcError> {
        // consume the receiver, and take the reader out
        let mut reader = receiver.reader.into_inner();

        let entry_id = self.incrementor.next().unwrap();

        match reader.add_to_iocp(&self.iocp, entry_id) {
            Ok(()) => {
                win32_trace!(
                    "[# {:?}] ReceiverSet add {:?}, id {}",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    entry_id
                );
                self.readers.push(reader);
            },
            Err(WinIpcError::ChannelClosed) => {
                // If the sender has already been closed, we need to stash this information,
                // so we can report the corresponding event in the next `select()` call.
                win32_trace!(
                    "[# {:?}] ReceiverSet add {:?} (closed), id {}",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    entry_id
                );
                self.closed_readers.push(entry_id);
            },
            Err(err) => return Err(err),
        };

        Ok(entry_id)
    }

    /// Windows ties a pipe to its completion port for good, so it always stays in the set.
    pub fn remove(&mut self, _id: u64) -> Option<OsIpcReceiver> {
        None
    }

    /// Conclude an async read operation on any of the receivers in the set.
    ///
    /// This fetches a completion event from the set's IOCP;
    /// finds the matching `MessageReader`;
    /// removes it from the list of active readers
    /// (since no operation is in flight on this reader at this point);
    /// and notifies the reader of the completion event.
    ///
    /// If the IOCP call is successful, this returns the respective reader,
    /// along with an inner status describing the type of event received.
    /// This can be a success status, indicating data has been received,
    /// and is ready to be picked up with `get_message()` on the reader;
    /// an error status indicating that the sender connected to this receiver
    /// has closed the connection;
    /// or some other I/O error status.
    ///
    /// Unless a "closed" status is returned,
    /// the respective reader remains a member of the set,
    /// and the caller should add it back to the list of active readers
    /// after kicking off a new read operation on it.
    ///
    /// `None` if the event was for something else. Another process that has the same pipe can
    /// cause such events, so the kernel's own record of the read decides.
    fn fetch_iocp_result(
        &mut self,
        wait: u32,
    ) -> Result<Option<(MessageReader, Result<(), WinIpcError>)>, WinError> {
        unsafe {
            let mut nbytes: u32 = 0;
            let mut completion_key = 0;
            let mut ov_ptr: *mut OVERLAPPED = ptr::null_mut();
            // XXX use GetQueuedCompletionStatusEx to dequeue multiple CP at once!
            // Note: GetQueuedCompletionStatus with a non-zero wait time sometimes
            // returns a timeout error before the wait time has elapsed.
            let result = GetQueuedCompletionStatus(
                self.iocp.as_raw(),
                &mut nbytes,
                &mut completion_key,
                &mut ov_ptr,
                wait,
            );
            win32_trace!(
                "[# {:?}] GetQueuedCS -> ok:{} nbytes:{} key:{:?}",
                self.iocp.as_raw(),
                result.is_ok(),
                nbytes,
                completion_key
            );
            if let Err(err) = result {
                // If the OVERLAPPED result is NULL, then the
                // function call itself failed or timed out.
                // Otherwise, the async IO operation failed, and
                // we get the error from the operation below.
                if ov_ptr.is_null() {
                    return Err(err);
                }
            }

            // Find the matching receiver
            let Some(reader_index) = self.readers.iter().position(|reader| {
                let raw_handle = reader.r#async.as_ref().unwrap().alias().handle.as_raw();
                raw_handle.0 as usize == completion_key
            }) else {
                return Ok(None);
            };
            let data = self.readers[reader_index].r#async.as_ref().unwrap().alias();
            let overlapped = ptr::addr_of!(data.ov.0.deref().0);
            if ptr::addr_of!((*overlapped).Internal).read_volatile() == STATUS_PENDING.0 as usize {
                return Ok(None);
            }
            let io_result =
                GetOverlappedResult(data.handle.as_raw(), overlapped, &mut nbytes, false);

            // Remove the entry from the set for now -- we will re-add it later,
            // if we can successfully initiate another async read operation.
            let mut reader = self.readers.swap_remove(reader_index);

            win32_trace!(
                "[# {:?}] result for receiver {:?}",
                self.iocp.as_raw(),
                reader.get_raw_handle()
            );

            // tell it about the completed IO op
            let result = reader.notify_completion(io_result);

            Ok(Some((reader, result)))
        }
    }

    pub fn select(&mut self) -> Result<Vec<OsIpcSelectionResult>, WinIpcError> {
        assert!(
            self.readers.len() + self.closed_readers.len() > 0,
            "selecting with no objects?"
        );
        win32_trace!(
            "[# {:?}] select() with {} active and {} closed receivers",
            self.iocp.as_raw(),
            self.readers.len(),
            self.closed_readers.len()
        );

        // the ultimate results
        let mut selection_results = vec![];

        // Process any pending "closed" events
        // from channels that got closed before being added to the set,
        // and thus received "closed" notifications while being added.
        self.closed_readers.drain(..).for_each(|entry_id| {
            selection_results.push(OsIpcSelectionResult::ChannelClosed(entry_id))
        });

        // Do this in a loop, because we may need to dequeue multiple packets to
        // read a complete message.
        while selection_results.is_empty() {
            let Some((mut reader, result)) = self.fetch_iocp_result(INFINITE)? else {
                continue;
            };

            // The other channels go on after an error in this one.
            let mut closed = result.is_err();

            if !closed {
                // Drain as many messages as we can.
                while let Some(ipc_message) = reader.get_message() {
                    win32_trace!(
                        "[# {:?}] receiver {:?} ({}) got a message",
                        self.iocp.as_raw(),
                        reader.get_raw_handle(),
                        reader.entry_id.unwrap()
                    );
                    selection_results.push(OsIpcSelectionResult::DataReceived(
                        reader.entry_id.unwrap(),
                        ipc_message,
                    ));
                }
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- no message",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );

                // Now that we are done frobbing the buffer,
                // we can safely initiate the next async read operation.
                closed = match reader.start_read() {
                    Ok(()) => {
                        // We just successfully reinstated it as an active reader --
                        // so add it back to the list.
                        //
                        // Note: `take()` is a workaround for the compiler not seeing
                        // that we won't actually be using it anymore after this...
                        self.readers.push(reader.take());
                        false
                    },
                    Err(_) => true,
                };
            }

            // If we got a "sender closed" notification --
            // either instead of new data,
            // or while trying to re-initiate an async read after receiving data --
            // add an event to this effect to the result list.
            if closed {
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- now closed!",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );
                selection_results.push(OsIpcSelectionResult::ChannelClosed(
                    reader.entry_id.unwrap(),
                ));
            }
        }

        win32_trace!("select() -> {} results", selection_results.len());
        Ok(selection_results)
    }

    pub fn try_select(&mut self) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        self.try_select_wait(0)
    }

    pub fn try_select_timeout(
        &mut self,
        duration: Duration,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        // Since try_select_wait sometimes returns prematurely, loop until it returns
        // an error or the specified duration has elapsed.
        let mut remaining = duration;
        loop {
            let entry = std::time::Instant::now();
            let v = self.try_select_wait(remaining.as_millis().try_into().unwrap_or(INFINITE));
            match v {
                Err(OsTrySelectError::Empty) => {
                    let rem = remaining.checked_sub(entry.elapsed());
                    if rem.is_none() {
                        return v;
                    }
                    remaining = rem.unwrap();
                },
                _ => return v,
            }
        }
    }

    // try_select_wait sometimes returns a timeout error before the wait time has expired.
    fn try_select_wait(
        &mut self,
        wait: u32,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        if self.readers.is_empty() && self.closed_readers.is_empty() {
            thread::sleep(Duration::from_millis(wait as u64));
            // The set is still empty since the current method is &mut self amd receivers
            // does not have interior mutability.
            win32_trace!(
                "[# {:?}] try_select_wait with 0 active and 0 closed receivers returning Empty",
                self.iocp.as_raw()
            );
            return Err(OsTrySelectError::Empty);
        }
        win32_trace!(
            "[# {:?}] try_select_wait() with {} active and {} closed receivers",
            self.iocp.as_raw(),
            self.readers.len(),
            self.closed_readers.len()
        );

        // the ultimate results
        let mut selection_results = vec![];

        // Process any pending "closed" events
        // from channels that got closed before being added to the set,
        // and thus received "closed" notifications while being added.
        self.closed_readers.drain(..).for_each(|entry_id| {
            selection_results.push(OsIpcSelectionResult::ChannelClosed(entry_id))
        });

        // Do this in a loop, because we may need to dequeue multiple packets to
        // read a complete message.
        while selection_results.is_empty() {
            let r = self.fetch_iocp_result(wait);
            let (mut reader, result) = if let Err(winerr) = r {
                // If operation timed out, return empty vector of results.
                // Note: sometimes fetch_iocp_result returns a timeout error prematurely.
                if winerr.clone().code() == HRESULT::from_win32(WAIT_TIMEOUT.0) {
                    return Err(OsTrySelectError::Empty);
                }
                Err(OsTrySelectError::IoError(winerr.into()))?
            } else {
                match r.unwrap() {
                    Some(event) => event,
                    None => continue,
                }
            };

            // The other channels go on after an error in this one.
            let mut closed = result.is_err();

            if !closed {
                // Drain as many messages as we can.
                while let Some(ipc_message) = reader.get_message() {
                    win32_trace!(
                        "[# {:?}] receiver {:?} ({}) got a message",
                        self.iocp.as_raw(),
                        reader.get_raw_handle(),
                        reader.entry_id.unwrap()
                    );
                    selection_results.push(OsIpcSelectionResult::DataReceived(
                        reader.entry_id.unwrap(),
                        ipc_message,
                    ));
                }
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- no message",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );

                // Now that we are done frobbing the buffer,
                // we can safely initiate the next async read operation.
                closed = match reader.start_read() {
                    Ok(()) => {
                        // We just successfully reinstated it as an active reader --
                        // so add it back to the list.
                        //
                        // Note: `take()` is a workaround for the compiler not seeing
                        // that we won't actually be using it anymore after this...
                        self.readers.push(reader.take());
                        false
                    },
                    Err(_) => true,
                };
            }

            // If we got a "sender closed" notification --
            // either instead of new data,
            // or while trying to re-initiate an async read after receiving data --
            // add an event to this effect to the result list.
            if closed {
                win32_trace!(
                    "[# {:?}] receiver {:?} ({}) -- now closed!",
                    self.iocp.as_raw(),
                    reader.get_raw_handle(),
                    reader.entry_id.unwrap()
                );
                selection_results.push(OsIpcSelectionResult::ChannelClosed(
                    reader.entry_id.unwrap(),
                ));
            }
        }

        if selection_results.is_empty() {
            win32_trace!("try_select_wait() -> Empty");
            Err(OsTrySelectError::Empty)
        } else {
            win32_trace!("try_select_wait() -> {} results", selection_results.len());
            Ok(selection_results)
        }
    }
}

impl OsIpcSelectionResult {
    pub fn unwrap(self) -> (u64, IpcMessage) {
        match self {
            OsIpcSelectionResult::DataReceived(id, ipc_message) => (id, ipc_message),
            OsIpcSelectionResult::ChannelClosed(id) => {
                panic!(
                    "OsIpcSelectionResult::unwrap(): receiver ID {} was closed!",
                    id
                )
            },
        }
    }
}

/// All copies in this process share one mapping. A new one for each could fail.
#[derive(Clone, Debug)]
pub struct OsIpcSharedMemory(Arc<Mapping>);

#[derive(Debug)]
struct Mapping {
    handle: WinHandle,
    view_handle: MEMORY_MAPPED_VIEW_ADDRESS,
    length: usize,
}

unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            let result = UnmapViewOfFile(self.view_handle);
            assert!(result.is_ok() || thread::panicking());
        }
    }
}

impl PartialEq for OsIpcSharedMemory {
    fn eq(&self, other: &OsIpcSharedMemory) -> bool {
        self.0.handle == other.0.handle
    }
}

impl Deref for OsIpcSharedMemory {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        assert!(!self.0.view_handle.Value.is_null() && self.0.handle.is_valid());
        unsafe { slice::from_raw_parts(self.0.view_handle.Value as _, self.0.length) }
    }
}

impl OsIpcSharedMemory {
    /// # Safety
    ///
    /// This is safe if there is only one reader/writer on the data.
    /// User can achieve this by not cloning [`IpcSharedMemory`]
    /// and serializing/deserializing only once.
    #[inline]
    pub unsafe fn deref_mut(&mut self) -> &mut [u8] {
        assert!(!self.0.view_handle.Value.is_null() && self.0.handle.is_valid());
        unsafe { slice::from_raw_parts_mut(self.0.view_handle.Value as _, self.0.length) }
    }

    pub fn take(self) -> Option<Vec<u8>> {
        Some((*self).to_vec())
    }
}

impl OsIpcSharedMemory {
    fn new(length: usize) -> Result<OsIpcSharedMemory, WinError> {
        unsafe {
            assert!(length < u32::MAX as usize);
            let (lhigh, llow) = (length.checked_shr(32).unwrap_or(0) as u32, length as u32);
            let handle = CreateFileMappingA(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE | SEC_COMMIT,
                lhigh,
                llow,
                None,
            )?;

            OsIpcSharedMemory::from_handle(WinHandle::new(handle), length)
        }
    }

    /// Checks what another process says about its memory. `None` if that isn't true.
    fn from_other_process(handle: WinHandle, length: u64) -> Option<OsIpcSharedMemory> {
        if length > MAX_MESSAGE_SIZE as u64 {
            return None;
        }
        let length = length as usize;
        let memory = OsIpcSharedMemory::from_handle(handle, length).ok()?;
        let mut information = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `information` has the size that the call gets.
        unsafe {
            VirtualQuery(
                Some(memory.0.view_handle.Value),
                &mut information,
                mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            );
        }
        // Reading memory that isn't there would end this process.
        let is_there = information.State == MEM_COMMIT && information.RegionSize >= length;
        is_there.then_some(memory)
    }

    // There is no easy way to query the size of the mapping -- you
    // can use NtQuerySection, but that's an undocumented NT kernel
    // API.  Instead we'll just always pass the length along.
    //
    // This function takes ownership of the handle, and will close it
    // when finished.
    fn from_handle(handle: WinHandle, length: usize) -> Result<OsIpcSharedMemory, WinError> {
        unsafe {
            // This fails if there is less memory than that. Zero would mean all there is.
            let address = MapViewOfFile(handle.as_raw(), FILE_MAP_ALL_ACCESS, 0, 0, length.max(1));
            if address.Value.is_null() {
                return Err(WinError::from_thread());
            }

            Ok(OsIpcSharedMemory(Arc::new(Mapping {
                handle,
                view_handle: address,
                length,
            })))
        }
    }

    pub fn from_byte(byte: u8, length: usize) -> OsIpcSharedMemory {
        unsafe {
            // panic if we can't create it
            let mem = OsIpcSharedMemory::new(length).unwrap();
            for element in slice::from_raw_parts_mut(mem.0.view_handle.Value as _, mem.0.length) {
                *element = byte;
            }
            mem
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> OsIpcSharedMemory {
        unsafe {
            // panic if we can't create it
            let mem = OsIpcSharedMemory::new(bytes.len()).unwrap();
            ptr::copy_nonoverlapping(bytes.as_ptr(), mem.0.view_handle.Value as _, bytes.len());
            mem
        }
    }
}

pub struct OsIpcOneShotServer {
    receiver: OsIpcReceiver,
}

impl OsIpcOneShotServer {
    pub fn new() -> Result<(OsIpcOneShotServer, String), WinError> {
        let pipe_id = make_pipe_id();
        let pipe_name = make_pipe_name(&pipe_id);
        let receiver = OsIpcReceiver::new_named(&pipe_name)?;
        Ok((OsIpcOneShotServer { receiver }, pipe_id.to_string()))
    }

    pub fn accept(self) -> Result<(OsIpcReceiver, IpcMessage), WinIpcError> {
        let receiver = self.receiver;
        receiver.accept(|| true)?;
        let ipc_message = receiver.recv()?;
        Ok((receiver, ipc_message))
    }

    /// Accepts only the process with this id. It's the one that opened the pipe, also if another
    /// process has inherited the handle and uses it.
    pub fn accept_from(
        self,
        process_id: u32,
        mut keep_waiting: impl FnMut() -> bool,
    ) -> Result<(OsIpcReceiver, IpcMessage), WinIpcError> {
        let receiver = self.receiver;
        while keep_waiting() {
            receiver.accept(&mut keep_waiting)?;
            let handle = receiver.reader.borrow().handle.as_raw();
            let mut client = 0;
            // SAFETY: `client` can hold the result.
            let result = unsafe { GetNamedPipeClientProcessId(handle, &mut client) };
            if result.is_ok() && client == process_id {
                while keep_waiting() {
                    match receiver.try_recv_timeout(ACCEPT_PAUSE) {
                        Err(WinIpcError::NoData) => {},
                        ipc_message => return Ok((receiver, ipc_message?)),
                    }
                }
            }
            // SAFETY: the call gets no pointers.
            unsafe { DisconnectNamedPipe(handle)? };
        }
        Err(WinIpcError::NoData)
    }
}

pub enum OsIpcChannel {
    Sender(OsIpcSender),
    Receiver(OsIpcReceiver),
}

#[derive(Debug)]
pub struct OsOpaqueIpcChannel {
    handle: WinHandle,
}

impl OsOpaqueIpcChannel {
    fn new(handle: WinHandle) -> OsOpaqueIpcChannel {
        OsOpaqueIpcChannel { handle }
    }

    /// `None` if this has already been taken, or if another process can still read from it. It
    /// could interfere with our reads. Those who send a receiver don't keep it.
    pub fn to_receiver(&mut self) -> Option<OsIpcReceiver> {
        self.take()
            .filter(|handle| !broker::is_used() || broker::is_only_handle(handle))
            .map(OsIpcReceiver::from_handle)
    }

    /// `None` if this has already been taken.
    pub fn to_sender(&mut self) -> Option<OsIpcSender> {
        self.take().map(OsIpcSender::from_handle)
    }

    fn take(&mut self) -> Option<WinHandle> {
        self.handle.is_valid().then(|| self.handle.take())
    }
}

#[derive(Debug, Error)]
pub enum WinIpcError {
    #[error("Windows Error {0}.")]
    WinError(#[from] WinError),
    #[error("Channel Closed.")]
    ChannelClosed,
    #[error("No Data.")]
    NoData,
    #[error("The message is too large.")]
    TooLarge,
    #[error("The receiver doesn't read its messages.")]
    GivenUp,
}

impl WinIpcError {
    /// For channels that `send_queue` gave up.
    pub(super) fn given_up() -> WinIpcError {
        WinIpcError::GivenUp
    }

    pub fn channel_is_closed(&self) -> bool {
        matches!(self, Self::ChannelClosed)
    }
}

impl From<WinIpcError> for crate::IpcError {
    fn from(error: WinIpcError) -> Self {
        match error {
            WinIpcError::ChannelClosed => crate::IpcError::Disconnected,
            e => crate::IpcError::Io(io::Error::from(e)),
        }
    }
}

impl From<WinIpcError> for crate::TryRecvError {
    fn from(error: WinIpcError) -> Self {
        match error {
            WinIpcError::ChannelClosed => {
                crate::TryRecvError::IpcError(crate::IpcError::Disconnected)
            },
            WinIpcError::NoData => crate::TryRecvError::Empty,
            e => crate::TryRecvError::IpcError(crate::IpcError::Io(io::Error::from(e))),
        }
    }
}

impl From<WinIpcError> for io::Error {
    fn from(error: WinIpcError) -> io::Error {
        match error {
            WinIpcError::ChannelClosed => {
                // This is the error code we originally got from the Windows API
                // to signal the "channel closed" (no sender) condition --
                // so hand it back to the Windows API to create an appropriate `Error` value.
                io::Error::from_raw_os_error(ERROR_BROKEN_PIPE.0 as i32)
            },
            WinIpcError::NoData => io::Error::new(
                io::ErrorKind::WouldBlock,
                "Win channel has no data available",
            ),
            WinIpcError::TooLarge => io::Error::from_raw_os_error(ERROR_INVALID_DATA.0 as i32),
            WinIpcError::GivenUp => io::ErrorKind::TimedOut.into(),
            WinIpcError::WinError(err) => io::Error::from_raw_os_error(err.code().0),
        }
    }
}
