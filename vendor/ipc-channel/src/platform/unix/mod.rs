// Copyright 2015 The Servo Project Developers. See the COPYRIGHT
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
use libc::{
    self, linger, CMSG_DATA, CMSG_LEN, CMSG_SPACE, MAP_FAILED, MAP_SHARED, PROT_READ, PROT_WRITE,
    SOCK_SEQPACKET, SOL_SOCKET,
};
use libc::{c_char, c_int, c_void, getsockopt, SO_LINGER, S_IFMT, S_IFSOCK};
use libc::{iovec, msghdr, off_t, recvmsg, sendmsg};
use libc::{sa_family_t, setsockopt, size_t, sockaddr, sockaddr_un, socketpair, socklen_t};
use libc::{EAGAIN, EWOULDBLOCK};
use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Token};
use rustc_hash::FxHasher;
use std::borrow::Cow;
use std::cell::Cell;
use std::cmp;
use std::collections::{HashMap, VecDeque};
use std::convert::TryInto;
use std::ffi::{c_uint, CString};
use std::fmt::{self, Debug, Formatter};
use std::hash::BuildHasherDefault;
use std::io;
use std::mem;
use std::ops::{Deref, RangeFrom};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::{Builder, TempDir};
use thiserror::Error;
pub(super) use UnixError as OsError;

const MAX_FDS_IN_CMSG: u32 = 64;

/// The largest message there can be. The receiver copies it, so there has to be a limit.
const MAX_MESSAGE_SIZE: usize = 1 << 30;

/// How many messages of one channel are read before it is the turn of the others.
const MESSAGES_PER_TURN: usize = 32;

/// How much is read from all channels together before it is handled, in bytes. A single message
/// can be larger. Files count too, because a process can only have so many of them open.
const MAX_PER_TURN: usize = 4 * 1024 * 1024;

/// Space for the file descriptors of a message, aligned for the headers in it.
const CONTROL_LENGTH: usize = unsafe { CMSG_SPACE(MAX_FDS_IN_CMSG * 4) } as usize / 8 + 1;
type ControlBuffer = [u64; CONTROL_LENGTH];

// The value of SO_SNDBUF is not the size we are actually allowed to use...
// Empirically, we have to deduct 32 bytes from that on Linux.
//
// On FreeBSD the control messages share the buffer space with the normal data
// The kernel-side representation of an SCM_RIGHTS message consists of the
// cmsghdr, followed by the pointers to the file descriptors. Thus, the amount
// we need to deduct from SO_SNDBUF depends on the number of file descriptors.
//
// A safe solution is to budget for all MAX_FDS_IN_CMSG file descriptors being
// present, each taking up 8 bytes regardless of the target.
const RESERVED_SIZE: usize = unsafe { CMSG_SPACE(MAX_FDS_IN_CMSG * 8) } as usize;

#[cfg(any(target_os = "linux", target_os = "illumos", target_os = "freebsd"))]
const SOCK_FLAGS: c_int = libc::SOCK_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "illumos", target_os = "freebsd")))]
const SOCK_FLAGS: c_int = 0;

#[cfg(any(target_os = "linux", target_os = "illumos", target_os = "freebsd"))]
const RECVMSG_FLAGS: c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(not(any(target_os = "linux", target_os = "illumos", target_os = "freebsd")))]
const RECVMSG_FLAGS: c_int = 0;

#[cfg(target_env = "gnu")]
type IovLen = usize;

#[cfg(not(target_env = "gnu"))]
type IovLen = i32;
#[cfg(target_env = "gnu")]
type MsgControlLen = size_t;
#[cfg(not(target_env = "gnu"))]
type MsgControlLen = socklen_t;

#[derive(Debug, Error)]
pub enum OsTrySelectError {
    #[error("Error in IO: {0}.")]
    IoError(#[from] UnixError),
    #[error("No messages were received and no disconnections occurred.")]
    Empty,
}

unsafe fn new_sockaddr_un(path: *const c_char) -> (sockaddr_un, usize) {
    let mut sockaddr: sockaddr_un = mem::zeroed();
    libc::strncpy(
        sockaddr.sun_path.as_mut_ptr(),
        path,
        sockaddr.sun_path.len() - 1,
    );
    sockaddr.sun_family = libc::AF_UNIX as sa_family_t;
    (sockaddr, mem::size_of::<sockaddr_un>())
}

static SYSTEM_SENDBUF_SIZE: LazyLock<usize> = LazyLock::new(|| {
    let (tx, _) = channel().expect("Failed to obtain a socket for checking maximum send size");
    tx.get_system_sendbuf_size()
        .expect("Failed to obtain maximum send size for socket")
});

// The pid of the current process which is used to create unique IDs
static PID: LazyLock<u32> = LazyLock::new(std::process::id);

// A global count used to create unique IDs
static SHM_COUNT: AtomicUsize = AtomicUsize::new(0);

pub fn channel() -> Result<(OsIpcSender, OsIpcReceiver), UnixError> {
    let mut results = [0, 0];
    unsafe {
        if socketpair(
            libc::AF_UNIX,
            SOCK_SEQPACKET | SOCK_FLAGS,
            0,
            &mut results[0],
        ) >= 0
        {
            let mut sender = OsIpcSender::from_fd(results[0]);
            let receiver = OsIpcReceiver::from_fd(results[1]);
            sender.receiver_is_here = receiver.is_here.clone();
            receiver
                .is_here
                .store(send_queue::new_receiver_stays_here(), Ordering::Relaxed);
            Ok((sender, receiver))
        } else {
            Err(UnixError::last())
        }
    }
}

#[derive(Clone, Copy)]
struct PollEntry {
    pub id: u64,
    pub fd: RawFd,
}

#[derive(Debug)]
pub struct OsIpcReceiver {
    fd: Cell<c_int>,
    /// Tells the sender from the same `channel` call whether this is still in the same process.
    is_here: Arc<AtomicBool>,
}

impl Drop for OsIpcReceiver {
    fn drop(&mut self) {
        unsafe {
            let fd = self.fd.get();
            if fd >= 0 {
                let result = libc::close(fd);
                assert!(
                    thread::panicking() || result == 0,
                    "closed receiver (fd: {}): {}",
                    fd,
                    UnixError::last(),
                );
            }
        }
    }
}

impl OsIpcReceiver {
    fn from_fd(fd: c_int) -> OsIpcReceiver {
        OsIpcReceiver {
            fd: Cell::new(fd),
            is_here: Arc::default(),
        }
    }

    fn consume_fd(&self) -> c_int {
        let fd = self.fd.get();
        self.fd.set(-1);
        fd
    }

    pub fn consume(&self) -> OsIpcReceiver {
        OsIpcReceiver {
            fd: Cell::new(self.consume_fd()),
            is_here: self.is_here.clone(),
        }
    }

    #[allow(clippy::type_complexity)]
    pub fn recv(&self) -> Result<IpcMessage, UnixError> {
        recv(self.fd.get(), BlockingMode::Blocking)
    }

    #[allow(clippy::type_complexity)]
    pub fn try_recv(&self) -> Result<IpcMessage, UnixError> {
        recv(self.fd.get(), BlockingMode::Nonblocking)
    }

    #[allow(clippy::type_complexity)]
    pub fn try_recv_timeout(&self, duration: Duration) -> Result<IpcMessage, UnixError> {
        recv(self.fd.get(), BlockingMode::Timeout(duration))
    }
}

/// How much memory and other files may be on their way in one socket, because they don't count for
/// its size. A single message may have more.
const MAX_ATTACHED: usize = 32 * 1024 * 1024;

/// The second value is how much was attached to messages since the socket was last empty.
#[derive(Debug)]
struct SharedFileDescriptor(c_int, AtomicUsize);

impl Drop for SharedFileDescriptor {
    fn drop(&mut self) {
        unsafe {
            let result = libc::close(self.0);
            assert!(thread::panicking() || result == 0);
        }
    }
}

#[derive(Debug, Clone)]
pub struct OsIpcSender {
    fd: Arc<SharedFileDescriptor>,
    receiver_is_here: Arc<AtomicBool>,
}

impl OsIpcSender {
    fn from_fd(fd: c_int) -> OsIpcSender {
        OsIpcSender {
            fd: Arc::new(SharedFileDescriptor(fd, AtomicUsize::new(0))),
            receiver_is_here: Arc::default(),
        }
    }

    /// Maximum size of the kernel buffer used for transfers over this channel.
    ///
    /// Note: This is *not* the actual maximal packet size we are allowed to use...
    /// Some of it is reserved by the kernel for bookkeeping.
    fn get_system_sendbuf_size(&self) -> Result<usize, UnixError> {
        unsafe {
            let mut socket_sendbuf_size: c_int = 0;
            let mut socket_sendbuf_size_len = mem::size_of::<c_int>() as socklen_t;
            if getsockopt(
                self.fd.0,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &mut socket_sendbuf_size as *mut _ as *mut c_void,
                &mut socket_sendbuf_size_len as *mut socklen_t,
            ) < 0
            {
                return Err(UnixError::last());
            }
            Ok(socket_sendbuf_size.try_into().unwrap())
        }
    }

    /// Maximum data size that can be transferred over this channel in a single packet.
    ///
    /// This is the size of the main data chunk only --
    /// it's independent of any auxiliary data (FDs) transferred along with it.
    ///
    /// It is the total size of the kernel buffer, minus the part reserved by the kernel and the
    /// header. Larger data travels in a memory file.
    pub fn get_max_fragment_size() -> usize {
        *SYSTEM_SENDBUF_SIZE - RESERVED_SIZE - mem::size_of::<usize>()
    }

    pub fn send(
        &self,
        data: &[u8],
        channels: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
    ) -> Result<(), UnixError> {
        let message = OutgoingMessage::new(data, channels, shared_memory_regions)?;
        send_queue::send(self, message)
    }

    /// Sends a message, and waits while there is no space for it.
    pub(super) fn send_and_wait(&self, mut message: OutgoingMessage) -> Result<(), UnixError> {
        let mut has_waited = false;
        loop {
            match self.send_now(message) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Failed(error)) => return Err(error),
                Err(TrySendError::Full(unsent)) => message = unsent,
            }
            poll(self.fd.0, libc::POLLOUT, -1)?;
            // It can also be something else than the socket that is full.
            if has_waited {
                thread::sleep(Duration::from_millis(1));
            }
            has_waited = true;
        }
    }

    /// Sends a message if there is space for it.
    pub(super) fn try_send<'a>(
        &self,
        message: OutgoingMessage<'a>,
    ) -> Result<(), TrySendError<OutgoingMessage<'a>, UnixError>> {
        let attached = message.attached();
        if attached > 0 {
            if self.is_empty() {
                self.fd.1.store(0, Ordering::Relaxed);
            }
            let before = self.fd.1.load(Ordering::Relaxed);
            if before > 0 && before + attached > MAX_ATTACHED {
                return Err(TrySendError::Full(message));
            }
        }
        self.send_now(message)?;
        self.fd.1.fetch_add(attached, Ordering::Relaxed);
        Ok(())
    }

    /// Whether the receiver has taken everything out of the socket.
    fn is_empty(&self) -> bool {
        let mut unread: c_int = 0;
        // SAFETY: `unread` can hold the result.
        let result = unsafe { libc::ioctl(self.fd.0, libc::TIOCOUTQ, &mut unread) };
        result == 0 && unread == 0
    }

    fn send_now<'a>(
        &self,
        mut message: OutgoingMessage<'a>,
    ) -> Result<(), TrySendError<OutgoingMessage<'a>, UnixError>> {
        loop {
            match message.send(self.fd.0) {
                Ok(()) => return Ok(()),
                Err(UnixError::Errno(libc::EINTR)) => {},
                // The last one means that too many files are on their way, in all sockets together.
                Err(UnixError::Errno(code))
                    if code == EAGAIN || code == EWOULDBLOCK || code == libc::ETOOMANYREFS =>
                {
                    return Err(TrySendError::Full(message));
                },
                // The kernel has no memory in one piece for a packet of this size.
                Err(UnixError::Errno(libc::ENOBUFS)) if message.data.len() > 2000 => {
                    message.move_to_file().map_err(TrySendError::Failed)?;
                },
                Err(error) => return Err(TrySendError::Failed(error)),
            }
        }
    }

    /// A number for this channel, which all of its senders in this process have in common.
    pub(super) fn channel_id(&self) -> Result<u64, UnixError> {
        let mut cookie = 0u64;
        let mut size = mem::size_of_val(&cookie) as socklen_t;
        let result = unsafe {
            getsockopt(
                self.fd.0,
                SOL_SOCKET,
                libc::SO_COOKIE,
                &mut cookie as *mut _ as *mut c_void,
                &mut size,
            )
        };
        if result < 0 {
            return Err(UnixError::last());
        }
        Ok(cookie)
    }

    pub(super) fn receiver_is_here(&self) -> bool {
        self.receiver_is_here.load(Ordering::Relaxed)
    }

    pub(super) fn receiver_is_gone(&self) -> bool {
        poll(self.fd.0, 0, 0).map_or(true, |events| events != 0)
    }

    pub fn connect(name: String) -> Result<OsIpcSender, UnixError> {
        let name = CString::new(name).unwrap();
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, SOCK_SEQPACKET | SOCK_FLAGS, 0);
            if fd < 0 {
                return Err(UnixError::last());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let (sockaddr, len) = new_sockaddr_un(name.as_ptr());
            if libc::connect(
                fd.as_raw_fd(),
                &sockaddr as *const _ as *const sockaddr,
                len as socklen_t,
            ) < 0
            {
                return Err(UnixError::last());
            }

            Ok(OsIpcSender::from_fd(fd.into_raw_fd()))
        }
    }
}

#[derive(Debug)]
pub enum OsIpcChannel {
    Sender(OsIpcSender),
    Receiver(OsIpcReceiver),
}

/// A message for a socket. It always goes in one piece, so that the receiver never has to wait for
/// the rest of it: the other process could keep it waiting forever.
pub struct OutgoingMessage<'a> {
    /// The size of the data, which is sent along with it.
    size: usize,
    /// Empty if the data is in a file.
    data: Cow<'a, [u8]>,
    /// A memory file with the data, if there is too much for a packet.
    file: Option<BackingStore>,
    channels: Vec<OsIpcChannel>,
    shared_memory_regions: Vec<OsIpcSharedMemory>,
}

impl<'a> OutgoingMessage<'a> {
    fn new(
        data: &'a [u8],
        channels: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
    ) -> Result<Self, UnixError> {
        for channel in &channels {
            if let OsIpcChannel::Receiver(receiver) = channel {
                receiver.is_here.store(false, Ordering::Relaxed);
            }
        }
        let mut message = Self {
            size: data.len(),
            data: data.into(),
            file: None,
            channels,
            shared_memory_regions,
        };
        if data.len() > OsIpcSender::get_max_fragment_size() {
            message.move_to_file()?;
        }
        Ok(message)
    }

    fn move_to_file(&mut self) -> Result<(), UnixError> {
        if self.size > MAX_MESSAGE_SIZE {
            return Err(UnixError::Errno(libc::EMSGSIZE));
        }
        let store = BackingStore::new(0)?;
        let mut written = 0;
        while written < self.size {
            let rest = &self.data[written..];
            // The kernel copies the data, which is faster than mapping the file.
            let result = unsafe {
                libc::pwrite(
                    store.fd(),
                    rest.as_ptr() as *const c_void,
                    rest.len(),
                    written as off_t,
                )
            };
            match result.cmp(&0) {
                cmp::Ordering::Greater => written += result as usize,
                cmp::Ordering::Equal => return Err(UnixError::Errno(libc::EIO)),
                cmp::Ordering::Less => match UnixError::last() {
                    UnixError::Errno(libc::EINTR) => {},
                    error => return Err(error),
                },
            }
        }
        self.data = Cow::default();
        self.file = Some(store);
        Ok(())
    }

    fn send(&self, fd: c_int) -> Result<(), UnixError> {
        let fds: Vec<c_int> = self
            .channels
            .iter()
            .map(OsIpcChannel::fd)
            .chain(
                self.shared_memory_regions
                    .iter()
                    .map(|region| region.0.store.fd()),
            )
            .chain(self.file.iter().map(BackingStore::fd))
            .collect();
        if fds.len() > MAX_FDS_IN_CMSG as usize {
            return Err(UnixError::Errno(libc::E2BIG));
        }

        let mut iovec = [
            iovec {
                iov_base: &self.size as *const _ as *mut c_void,
                iov_len: mem::size_of_val(&self.size),
            },
            iovec {
                iov_base: self.data.as_ptr() as *mut c_void,
                iov_len: self.data.len(),
            },
        ];
        let mut control = [0; CONTROL_LENGTH];
        let mut msghdr = new_msghdr(&mut iovec, &mut control);
        // SAFETY: `control` is aligned, and has space for as many file descriptors as were
        // checked above. All pointers in `msghdr` are to values that outlive the calls.
        let result = unsafe {
            if fds.is_empty() {
                msghdr.msg_controllen = 0;
            } else {
                let length = mem::size_of_val(&fds[..]) as c_uint;
                let header = libc::CMSG_FIRSTHDR(&msghdr);
                (*header).cmsg_len = CMSG_LEN(length) as MsgControlLen;
                (*header).cmsg_level = SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                ptr::copy_nonoverlapping(fds.as_ptr(), CMSG_DATA(header) as *mut c_int, fds.len());
                msghdr.msg_controllen = CMSG_SPACE(length) as MsgControlLen;
            }
            // Other processes can have the same socket, so whether this waits can't be left to
            // its settings.
            sendmsg(fd, &msghdr, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
        };
        if result < 0 {
            return Err(UnixError::last());
        }
        Ok(())
    }

    /// How much memory and other resources this holds, roughly, in bytes.
    pub(super) fn weight(&self) -> usize {
        let shared: usize = self
            .shared_memory_regions
            .iter()
            .map(|region| region.len())
            .sum();
        let files = self.channels.len() + self.shared_memory_regions.len();
        self.size + shared + files * send_queue::WEIGHT_OF_CHANNEL
    }

    /// How much of that doesn't count for the size of the socket.
    fn attached(&self) -> usize {
        self.weight() - self.data.len()
    }

    pub(super) fn into_owned(self) -> OutgoingMessage<'static> {
        OutgoingMessage {
            size: self.size,
            data: self.data.into_owned().into(),
            file: self.file,
            channels: self.channels,
            shared_memory_regions: self.shared_memory_regions,
        }
    }
}

impl OsIpcChannel {
    fn fd(&self) -> c_int {
        match *self {
            OsIpcChannel::Sender(ref sender) => sender.fd.0,
            OsIpcChannel::Receiver(ref receiver) => receiver.fd.get(),
        }
    }
}

pub struct OsIpcReceiverSet {
    incrementor: RangeFrom<u64>,
    poll: Poll,
    pollfds: HashMap<Token, PollEntry, BuildHasherDefault<FxHasher>>,
    events: Events,
    /// Channels that may have more messages, in the order of their turns. The kernel only tells
    /// about them once.
    ready: VecDeque<Token>,
}

impl Drop for OsIpcReceiverSet {
    fn drop(&mut self) {
        for &PollEntry { id: _, fd } in self.pollfds.values() {
            let result = unsafe { libc::close(fd) };
            assert!(thread::panicking() || result == 0);
        }
    }
}

impl OsIpcReceiverSet {
    pub fn new() -> Result<OsIpcReceiverSet, UnixError> {
        let fx = BuildHasherDefault::<FxHasher>::default();
        Ok(OsIpcReceiverSet {
            incrementor: 0..,
            poll: Poll::new()?,
            pollfds: HashMap::with_hasher(fx),
            events: Events::with_capacity(10),
            ready: VecDeque::new(),
        })
    }

    pub fn add(&mut self, receiver: OsIpcReceiver) -> Result<u64, UnixError> {
        let last_index = self.incrementor.next().unwrap();
        let fd = receiver.fd.get();
        let fd_token = Token(fd as usize);
        let poll_entry = PollEntry { id: last_index, fd };
        self.poll
            .registry()
            .register(&mut SourceFd(&fd), fd_token, Interest::READABLE)?;
        receiver.consume_fd();
        self.pollfds.insert(fd_token, poll_entry);
        Ok(last_index)
    }

    pub fn remove(&mut self, id: u64) -> Option<OsIpcReceiver> {
        let (&token, &PollEntry { fd, .. }) =
            self.pollfds.iter().find(|(_, entry)| entry.id == id)?;
        let _ = self.poll.registry().deregister(&mut SourceFd(&fd));
        self.pollfds.remove(&token);
        self.ready.retain(|&ready| ready != token);
        Some(OsIpcReceiver::from_fd(fd))
    }

    pub fn select(&mut self) -> Result<Vec<OsIpcSelectionResult>, UnixError> {
        // Poll until there is a result. A malformed message gives none.
        loop {
            let results = self.poll(None)?;
            if !results.is_empty() {
                return Ok(results);
            }
        }
    }

    pub fn try_select(&mut self) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        // Non-blocking poll to receive zero or more events.
        self.try_select_timeout(Duration::ZERO)
    }

    pub fn try_select_timeout(
        &mut self,
        duration: Duration,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        // Poll for the specified duration until we receive zero or more events.
        let results = self.poll(Some(duration))?;
        if results.is_empty() {
            Err(OsTrySelectError::Empty)
        } else {
            Ok(results)
        }
    }

    fn poll(&mut self, duration: Option<Duration>) -> Result<Vec<OsIpcSelectionResult>, UnixError> {
        let duration = if self.ready.is_empty() {
            duration
        } else {
            Some(Duration::ZERO)
        };
        self.events.clear();
        match self.poll.poll(&mut self.events, duration) {
            Err(error) if error.kind() != io::ErrorKind::Interrupted => return Err(error.into()),
            _ => {},
        }
        for event in &self.events {
            if !self.ready.contains(&event.token()) {
                self.ready.push_back(event.token());
            }
        }

        let mut selection_results = Vec::new();
        let mut received = 0;
        for _ in 0..self.ready.len() {
            if received >= MAX_PER_TURN {
                break;
            }
            let Some(token) = self.ready.pop_front() else {
                break;
            };
            let Some(&PollEntry { id, fd }) = self.pollfds.get(&token) else {
                continue;
            };
            let mut turns = 0..MESSAGES_PER_TURN;
            loop {
                if turns.next().is_none() || received >= MAX_PER_TURN {
                    // A process that sends all the time must not keep the others waiting.
                    self.ready.push_back(token);
                    break;
                }
                match recv(fd, BlockingMode::Nonblocking) {
                    Ok(ipc_message) => {
                        let files = ipc_message.os_ipc_channels.len()
                            + ipc_message.os_ipc_shared_memory_regions.len();
                        received += ipc_message.data.len() + files * send_queue::WEIGHT_OF_CHANNEL;
                        selection_results.push(OsIpcSelectionResult::DataReceived(id, ipc_message));
                    },
                    Err(UnixError::Errno(code)) if code == EWOULDBLOCK || code == EAGAIN => {
                        // We tried to read another message from the file descriptor and
                        // it would have blocked, so we have exhausted all of the data
                        // pending to read.
                        break;
                    },
                    // Several processes can send on the same channel, so it stays open.
                    Err(UnixError::MalformedMessage) => {},
                    // Whatever happens to one channel, the others have to go on.
                    Err(_) => {
                        self.pollfds.remove(&token);
                        let _ = self.poll.registry().deregister(&mut SourceFd(&fd));
                        unsafe {
                            libc::close(fd);
                        }

                        selection_results.push(OsIpcSelectionResult::ChannelClosed(id));
                        break;
                    },
                }
            }
        }

        Ok(selection_results)
    }
}

pub enum OsIpcSelectionResult {
    DataReceived(u64, IpcMessage),
    ChannelClosed(u64),
}

impl OsIpcSelectionResult {
    pub fn unwrap(self) -> (u64, IpcMessage) {
        match self {
            OsIpcSelectionResult::DataReceived(id, ipc_message) => (id, ipc_message),
            OsIpcSelectionResult::ChannelClosed(id) => {
                panic!("OsIpcSelectionResult::unwrap(): receiver ID {id} was closed!")
            },
        }
    }
}

#[derive(Debug)]
pub struct OsOpaqueIpcChannel {
    fd: c_int,
}

impl Drop for OsOpaqueIpcChannel {
    fn drop(&mut self) {
        // Another process decides how many channels it sends, so there can be some that the
        // message doesn't use.
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

impl OsOpaqueIpcChannel {
    /// `None` if this channel has already been taken.
    pub fn to_sender(&mut self) -> Option<OsIpcSender> {
        self.take_fd().map(OsIpcSender::from_fd)
    }

    /// `None` if this channel has already been taken.
    pub fn to_receiver(&mut self) -> Option<OsIpcReceiver> {
        self.take_fd().map(OsIpcReceiver::from_fd)
    }

    fn take_fd(&mut self) -> Option<c_int> {
        let fd = mem::replace(&mut self.fd, -1);
        (fd >= 0).then_some(fd)
    }
}

pub struct OsIpcOneShotServer {
    fd: c_int,

    // Object representing the temporary directory the socket was created in.
    // The directory is automatically deleted (along with the socket inside it)
    // when this field is dropped.
    _temp_dir: TempDir,
}

impl Drop for OsIpcOneShotServer {
    fn drop(&mut self) {
        unsafe {
            let result = libc::close(self.fd);
            assert!(thread::panicking() || result == 0);
        }
    }
}

impl OsIpcOneShotServer {
    pub fn new() -> Result<(OsIpcOneShotServer, String), UnixError> {
        unsafe {
            let fd = libc::socket(libc::AF_UNIX, SOCK_SEQPACKET | SOCK_FLAGS, 0);
            if fd < 0 {
                return Err(UnixError::last());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            let temp_dir = Builder::new().tempdir()?;
            let socket_path = temp_dir.path().join("socket");
            let path_string = socket_path.to_str().unwrap();

            let path_c_string = CString::new(path_string).unwrap();
            let (sockaddr, len) = new_sockaddr_un(path_c_string.as_ptr());
            if libc::bind(
                fd.as_raw_fd(),
                &sockaddr as *const _ as *const sockaddr,
                len as socklen_t,
            ) != 0
            {
                return Err(UnixError::last());
            }

            if libc::listen(fd.as_raw_fd(), 10) != 0 {
                return Err(UnixError::last());
            }

            Ok((
                OsIpcOneShotServer {
                    fd: fd.into_raw_fd(),
                    _temp_dir: temp_dir,
                },
                path_string.to_string(),
            ))
        }
    }

    #[allow(clippy::type_complexity)]
    pub fn accept(self) -> Result<(OsIpcReceiver, IpcMessage), UnixError> {
        let receiver = self.accept_connection()?;
        let ipc_message = receiver.recv()?;
        Ok((receiver, ipc_message))
    }

    /// Accepts only the process with this id.
    pub fn accept_from(
        self,
        process_id: u32,
        mut keep_waiting: impl FnMut() -> bool,
    ) -> Result<(OsIpcReceiver, IpcMessage), UnixError> {
        let pause = ACCEPT_PAUSE.as_millis() as c_int;
        while keep_waiting() {
            if poll(self.fd, libc::POLLIN, pause)? == 0 {
                continue;
            }
            let receiver = self.accept_connection()?;
            if connected_process(receiver.fd.get()) != Some(process_id) {
                continue;
            }
            while keep_waiting() {
                match receiver.try_recv_timeout(ACCEPT_PAUSE) {
                    Err(UnixError::Errno(EAGAIN)) => {},
                    ipc_message => return Ok((receiver, ipc_message?)),
                }
            }
        }
        Err(UnixError::Errno(libc::ETIMEDOUT))
    }

    fn accept_connection(&self) -> Result<OsIpcReceiver, UnixError> {
        unsafe {
            let sockaddr: *mut sockaddr = ptr::null_mut();
            let sockaddr_len: *mut socklen_t = ptr::null_mut();
            let client_fd = loop {
                // Another thread may start a process now, which must not get this one.
                #[cfg(any(target_os = "linux", target_os = "illumos", target_os = "freebsd"))]
                let client_fd = libc::accept4(self.fd, sockaddr, sockaddr_len, SOCK_FLAGS);
                #[cfg(not(any(target_os = "linux", target_os = "illumos", target_os = "freebsd")))]
                let client_fd = libc::accept(self.fd, sockaddr, sockaddr_len);
                if client_fd >= 0 {
                    break client_fd;
                }
                match UnixError::last() {
                    // The second one means that the other side is already gone.
                    UnixError::Errno(libc::EINTR | libc::ECONNABORTED) => {},
                    error => return Err(error),
                }
            };
            let receiver = OsIpcReceiver::from_fd(client_fd);
            make_socket_lingering(client_fd)?;
            Ok(receiver)
        }
    }
}

/// The process that connected a socket, as the kernel remembers it.
fn connected_process(fd: c_int) -> Option<u32> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = mem::size_of_val(&peer) as socklen_t;
    // SAFETY: `peer` has the size that the call gets.
    let result = unsafe {
        getsockopt(
            fd,
            SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut peer as *mut _ as *mut c_void,
            &mut size,
        )
    };
    (result == 0).then_some(peer.pid as u32)
}

// Make sure that the kernel doesn't return errors to readers if there's still data left after we
// close our end.
//
// See, for example, https://github.com/servo/ipc-channel/issues/29
fn make_socket_lingering(sockfd: c_int) -> Result<(), UnixError> {
    let linger = linger {
        l_onoff: 1,
        l_linger: 30,
    };
    let err = unsafe {
        setsockopt(
            sockfd,
            SOL_SOCKET,
            SO_LINGER,
            &linger as *const _ as *const c_void,
            mem::size_of::<linger>() as socklen_t,
        )
    };
    if err < 0 {
        let error = UnixError::last();
        if let UnixError::Errno(libc::EINVAL) = error {
            // If the other side of the connection is already closed, POSIX.1-2024 (and earlier
            // versions) require that setsockopt return EINVAL [1]. This is a bit unfortunate
            // because SO_LINGER for a closed socket is logically a no-op, which is why some OSes
            // like Linux don't follow this part of the spec. But other OSes like illumos do return
            // EINVAL here.
            //
            // SO_LINGER is widely understood and EINVAL should not occur for any other reason, so
            // accept those errors.
            //
            // Another option would be to call make_socket_lingering on the initial socket created
            // by libc::socket, but whether accept inherits a particular option is
            // implementation-defined [2]. This means that special-casing EINVAL is the most
            // portable thing to do.
            //
            // [1] https://pubs.opengroup.org/onlinepubs/9799919799/functions/setsockopt.html:
            //     "[EINVAL] The specified option is invalid at the specified socket level or the
            //     socket has been shut down."
            //
            // [2] https://pubs.opengroup.org/onlinepubs/9799919799/functions/accept.html: "It is
            //     implementation-defined which socket options, if any, on the accepted socket will
            //     have a default value determined by a value previously customized by setsockopt()
            //     on socket, rather than the default value used for other new sockets."
        } else {
            return Err(error);
        }
    }
    Ok(())
}

struct BackingStore {
    fd: c_int,
}

impl BackingStore {
    pub fn new(length: usize) -> Result<BackingStore, UnixError> {
        let count = SHM_COUNT.fetch_add(1, Ordering::Relaxed);
        let timestamp = UNIX_EPOCH.elapsed().unwrap();
        let name = CString::new(format!(
            "/ipc-channel-shared-memory.{}.{}.{}.{}",
            count,
            *PID,
            timestamp.as_secs(),
            timestamp.subsec_nanos()
        ))
        .unwrap();
        create_shmem(name, length).map(Self::from_fd)
    }

    pub fn from_fd(fd: c_int) -> BackingStore {
        BackingStore { fd }
    }

    pub fn fd(&self) -> c_int {
        self.fd
    }

    fn into_fd(self) -> c_int {
        mem::ManuallyDrop::new(self).fd
    }

    pub unsafe fn map_file(&self, length: size_t) -> Result<*mut u8, UnixError> {
        if length == 0 {
            // This will cause `mmap` to fail, so handle it explicitly.
            return Ok(ptr::null_mut());
        }
        let address = libc::mmap(
            ptr::null_mut(),
            length,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            self.fd,
            0,
        );
        if address == MAP_FAILED {
            return Err(UnixError::last());
        }
        Ok(address as *mut u8)
    }

    /// The size of the file, and how much of it is really there. The rest only takes space once
    /// it's used.
    fn sizes(&self) -> Result<(usize, usize), UnixError> {
        let mut st = mem::MaybeUninit::uninit();
        let st = unsafe {
            if libc::fstat(self.fd, st.as_mut_ptr()) != 0 {
                return Err(UnixError::last());
            }
            st.assume_init()
        };
        Ok((st.st_size as usize, st.st_blocks as usize * 512))
    }

    /// Reads the data of a message.
    fn read(&self, size: usize) -> Result<Vec<u8>, UnixError> {
        // Only memory files have seals. Other files could keep us waiting.
        let is_memory = unsafe { libc::fcntl(self.fd, libc::F_GET_SEALS) } >= 0;
        let (length, in_use) = self.sizes()?;
        if !is_memory || size > MAX_MESSAGE_SIZE || size != length || size > in_use {
            return Err(UnixError::MalformedMessage);
        }
        let mut data = Vec::new();
        data.try_reserve_exact(size)
            .map_err(|_| UnixError::MalformedMessage)?;
        while data.len() < size {
            let rest = size - data.len();
            let space = &mut data.spare_capacity_mut()[..rest];
            let (address, length) = (space.as_mut_ptr(), space.len());
            // SAFETY: the kernel writes only to that space, and says how much of it.
            unsafe {
                let result =
                    libc::pread(self.fd, address as *mut c_void, length, data.len() as off_t);
                if result <= 0 {
                    return Err(UnixError::MalformedMessage);
                }
                data.set_len(data.len() + result as usize);
            }
        }
        Ok(data)
    }
}

impl Drop for BackingStore {
    fn drop(&mut self) {
        unsafe {
            let result = libc::close(self.fd);
            assert!(thread::panicking() || result == 0);
        }
    }
}

/// All copies in this process share one mapping. A new one for each could fail.
#[derive(Clone)]
pub struct OsIpcSharedMemory(Arc<Mapping>);

struct Mapping {
    ptr: *mut u8,
    length: usize,
    store: BackingStore,
}

unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            if !self.ptr.is_null() {
                let result = libc::munmap(self.ptr as *mut c_void, self.length);
                assert!(thread::panicking() || result == 0);
            }
        }
    }
}

impl PartialEq for OsIpcSharedMemory {
    fn eq(&self, other: &OsIpcSharedMemory) -> bool {
        **self == **other
    }
}

impl Debug for OsIpcSharedMemory {
    fn fmt(&self, formatter: &mut Formatter) -> Result<(), fmt::Error> {
        (**self).fmt(formatter)
    }
}

impl Deref for OsIpcSharedMemory {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.0.ptr, self.0.length) }
    }
}

impl OsIpcSharedMemory {
    /// # Safety
    ///
    /// This is safe if there is only one reader/writer on the data.
    /// User can achieve this by not cloning [crate::ipc::IpcSharedMemory]
    /// and serializing/deserializing only once.
    #[inline]
    pub unsafe fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { slice::from_raw_parts_mut(self.0.ptr, self.0.length) }
    }

    pub fn take(self) -> Option<Vec<u8>> {
        Some((*self).to_vec())
    }
}

impl OsIpcSharedMemory {
    unsafe fn from_raw_parts(
        ptr: *mut u8,
        length: usize,
        store: BackingStore,
    ) -> OsIpcSharedMemory {
        OsIpcSharedMemory(Arc::new(Mapping { ptr, length, store }))
    }

    /// Maps memory that another process sent.
    fn from_received(store: BackingStore) -> Result<OsIpcSharedMemory, UnixError> {
        // Reading memory whose file has become shorter would end this process.
        let sealed = unsafe {
            libc::fcntl(store.fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK);
            let seals = libc::fcntl(store.fd(), libc::F_GET_SEALS);
            seals >= 0 && seals & libc::F_SEAL_SHRINK != 0
        };
        let (length, in_use) = store.sizes()?;
        // Senders write to all of it. Whoever copies it needs as much memory.
        if !sealed || length == 0 || length > in_use || length > MAX_MESSAGE_SIZE {
            return Err(UnixError::MalformedMessage);
        }
        unsafe {
            // The sender can forbid it with a seal, which must not close the channel.
            let address = store
                .map_file(length)
                .map_err(|_| UnixError::MalformedMessage)?;
            Ok(OsIpcSharedMemory::from_raw_parts(address, length, store))
        }
    }

    pub fn from_byte(byte: u8, length: usize) -> OsIpcSharedMemory {
        unsafe {
            let store = BackingStore::new(length).unwrap();
            let address = store.map_file(length).unwrap();
            for element in slice::from_raw_parts_mut(address, length) {
                *element = byte;
            }
            OsIpcSharedMemory::from_raw_parts(address, length, store)
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> OsIpcSharedMemory {
        unsafe {
            let store = BackingStore::new(bytes.len()).unwrap();
            let address = store.map_file(bytes.len()).unwrap();
            ptr::copy_nonoverlapping(bytes.as_ptr(), address, bytes.len());
            OsIpcSharedMemory::from_raw_parts(address, bytes.len(), store)
        }
    }
}

#[derive(Debug, Error)]
pub enum UnixError {
    Errno(c_int),
    ChannelClosed,
    /// Another process sent something that isn't a message. The channel stays usable.
    MalformedMessage,
    IoError(io::Error),
}

impl UnixError {
    /// For channels that `send_queue` gave up.
    pub(super) fn given_up() -> UnixError {
        UnixError::Errno(libc::EPIPE)
    }

    fn last() -> UnixError {
        UnixError::Errno(io::Error::last_os_error().raw_os_error().unwrap())
    }

    #[allow(dead_code)]
    pub fn channel_is_closed(&self) -> bool {
        matches!(self, UnixError::ChannelClosed)
    }
}

impl From<UnixError> for crate::IpcError {
    fn from(error: UnixError) -> Self {
        match error {
            UnixError::ChannelClosed => crate::IpcError::Disconnected,
            e => crate::IpcError::Io(io::Error::from(e)),
        }
    }
}

impl fmt::Display for UnixError {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        match self {
            UnixError::Errno(errno) => {
                fmt::Display::fmt(&io::Error::from_raw_os_error(*errno), fmt)
            },
            UnixError::ChannelClosed => write!(fmt, "All senders for this socket closed"),
            UnixError::MalformedMessage => write!(fmt, "Received a malformed message"),
            UnixError::IoError(e) => write!(fmt, "{e}"),
        }
    }
}

impl From<UnixError> for io::Error {
    fn from(unix_error: UnixError) -> io::Error {
        match unix_error {
            UnixError::Errno(errno) => io::Error::from_raw_os_error(errno),
            UnixError::ChannelClosed => io::Error::new(io::ErrorKind::ConnectionReset, unix_error),
            UnixError::MalformedMessage => io::Error::new(io::ErrorKind::InvalidData, unix_error),
            UnixError::IoError(e) => e,
        }
    }
}

impl From<UnixError> for crate::TryRecvError {
    fn from(error: UnixError) -> Self {
        match error {
            UnixError::ChannelClosed => {
                crate::TryRecvError::IpcError(crate::IpcError::Disconnected)
            },
            UnixError::Errno(code) if code == EAGAIN || code == EWOULDBLOCK => {
                crate::TryRecvError::Empty
            },
            e => crate::TryRecvError::IpcError(crate::IpcError::Io(io::Error::from(e))),
        }
    }
}

impl From<io::Error> for UnixError {
    fn from(e: io::Error) -> UnixError {
        if let Some(errno) = e.raw_os_error() {
            UnixError::Errno(errno)
        } else {
            assert!(e.kind() == io::ErrorKind::ConnectionReset);
            UnixError::ChannelClosed
        }
    }
}

#[derive(Copy, Clone)]
enum BlockingMode {
    Blocking,
    Nonblocking,
    Timeout(Duration),
}

fn recv(fd: c_int, blocking_mode: BlockingMode) -> Result<IpcMessage, UnixError> {
    if let BlockingMode::Timeout(duration) = blocking_mode {
        let events = libc::POLLIN | libc::POLLPRI | libc::POLLRDHUP;
        let timeout = duration.as_millis().try_into().unwrap_or(-1);
        if poll(fd, events, timeout)? == 0 {
            return Err(UnixError::Errno(EAGAIN));
        }
    }

    let capacity = OsIpcSender::get_max_fragment_size();
    let mut data: Vec<u8> = Vec::with_capacity(capacity);
    let mut size = 0usize;
    let mut control = [0; CONTROL_LENGTH];
    let mut iovec = [
        iovec {
            iov_base: &mut size as *mut _ as *mut c_void,
            iov_len: mem::size_of_val(&size),
        },
        iovec {
            iov_base: data.as_mut_ptr() as *mut c_void,
            iov_len: capacity,
        },
    ];
    let mut msghdr = new_msghdr(&mut iovec, &mut control);
    let bytes_read = loop {
        // The other end can have this same socket, so whether this waits can't be left to its
        // settings.
        let result = unsafe { recvmsg(fd, &mut msghdr, RECVMSG_FLAGS | libc::MSG_DONTWAIT) };
        if result >= 0 {
            break result as usize;
        }
        match UnixError::last() {
            UnixError::Errno(libc::EINTR) => {},
            UnixError::Errno(code)
                if (code == EAGAIN || code == EWOULDBLOCK)
                    && !matches!(blocking_mode, BlockingMode::Nonblocking) =>
            {
                poll(fd, libc::POLLIN | libc::POLLRDHUP, -1)?;
            },
            error => return Err(error),
        }
    };

    // Take the files first, so that they get closed whatever the message looks like.
    let mut stores = received_files(&msghdr);

    if bytes_read == 0 {
        // The end of the channel looks the same as an empty message.
        let events = poll(fd, libc::POLLRDHUP, 0)?;
        return Err(if events == 0 {
            UnixError::MalformedMessage
        } else {
            UnixError::ChannelClosed
        });
    }
    if msghdr.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0 {
        return Err(UnixError::MalformedMessage);
    }
    let length = bytes_read
        .checked_sub(mem::size_of_val(&size))
        .ok_or(UnixError::MalformedMessage)?;
    // SAFETY: the kernel has filled in this much of it.
    unsafe { data.set_len(length) };
    if size != length {
        // The data is in a file.
        let file = stores.pop().filter(|_| length == 0);
        data = file.ok_or(UnixError::MalformedMessage)?.read(size)?;
    }

    let (mut channels, mut shared_memory_regions) = (Vec::new(), Vec::new());
    for store in stores {
        if is_socket(store.fd()) {
            channels.push(OsOpaqueIpcChannel {
                fd: store.into_fd(),
            });
        } else {
            shared_memory_regions.push(OsIpcSharedMemory::from_received(store)?);
        }
    }
    Ok(IpcMessage::new(data, channels, shared_memory_regions))
}

/// The files that came with a message.
fn received_files(msghdr: &msghdr) -> Vec<BackingStore> {
    let mut stores = Vec::new();
    // SAFETY: the kernel has filled in the headers and says how long they are. Nothing else owns
    // the new file descriptors.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(msghdr);
        while !header.is_null() {
            // There are other kinds, whose data isn't file descriptors.
            if (*header).cmsg_level == SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let length = (*header).cmsg_len as usize - CMSG_LEN(0) as usize;
                let fds = CMSG_DATA(header) as *const c_int;
                for index in 0..length / mem::size_of::<c_int>() {
                    stores.push(BackingStore::from_fd(fds.add(index).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(msghdr, header);
        }
    }
    stores
}

/// Waits for one of the events, and returns those that happened. They always include that the
/// other side is gone.
fn poll(fd: c_int, events: i16, timeout: c_int) -> Result<i16, UnixError> {
    let mut entry = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        // SAFETY: the pointer is to one entry.
        if unsafe { libc::poll(&mut entry, 1, timeout) } >= 0 {
            return Ok(entry.revents);
        }
        match UnixError::last() {
            UnixError::Errno(libc::EINTR) => {},
            error => return Err(error),
        }
    }
}

// https://github.com/servo/ipc-channel/issues/192
fn new_msghdr(iovec: &mut [iovec], control: &mut ControlBuffer) -> msghdr {
    let mut msghdr: msghdr = unsafe { mem::zeroed() };
    msghdr.msg_name = ptr::null_mut();
    msghdr.msg_namelen = 0;
    msghdr.msg_iov = iovec.as_mut_ptr();
    msghdr.msg_iovlen = iovec.len() as IovLen;
    msghdr.msg_control = control.as_mut_ptr() as *mut c_void;
    msghdr.msg_controllen =
        unsafe { CMSG_SPACE(MAX_FDS_IN_CMSG * mem::size_of::<c_int>() as c_uint) } as MsgControlLen;
    msghdr.msg_flags = 0;
    msghdr
}

unsafe fn memfd_create(name: *const c_char, flags: c_uint) -> Result<c_int, UnixError> {
    let fd = unsafe { libc::memfd_create(name, flags) };
    if fd >= 0 {
        Ok(fd)
    } else {
        Err(UnixError::last())
    }
}

fn create_shmem(name: CString, length: usize) -> Result<c_int, UnixError> {
    unsafe {
        // The receiver makes sure that the file can't get shorter.
        let fd = memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)?;
        if libc::ftruncate(fd, length as off_t) != 0 {
            let error = UnixError::last();
            libc::close(fd);
            return Err(error);
        }
        Ok(fd)
    }
}

fn is_socket(fd: c_int) -> bool {
    unsafe {
        let mut st = mem::MaybeUninit::uninit();
        if libc::fstat(fd, st.as_mut_ptr()) != 0 {
            return false;
        }
        (st.assume_init().st_mode & S_IFMT) == S_IFSOCK
    }
}
