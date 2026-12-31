// Copyright 2015 The Servo Project Developers. See the COPYRIGHT
// file at the top-level directory of this distribution.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

use self::mach_sys::mach_port_deallocate;
use self::mach_sys::{kern_return_t, mach_msg_body_t, mach_msg_header_t, mach_msg_return_t};
use self::mach_sys::{mach_msg_guarded_port_descriptor_t, mach_msg_type_descriptor_t};
use self::mach_sys::{mach_msg_ool_descriptor_t, mach_msg_port_descriptor_t, mach_msg_type_name_t};
use self::mach_sys::{mach_msg_timeout_t, mach_port_limits_t, mach_port_msgcount_t};
use self::mach_sys::{mach_port_right_t, mach_port_t, mach_task_self_, vm_inherit_t};
use self::mach_sys::vm_region_submap_short_info_64;
pub use super::send_queue::{
    for_another_process,
    Waiting, turn_on as never_wait_for_other_processes, waiting_after_last_send,
};
use super::send_queue::{self, TrySendError};
use super::ACCEPT_PAUSE;
use crate::ipc::IpcMessage;
pub(super) use MachError as OsError;

use libc::{self, c_char, c_uint, c_void, size_t};
use rand::{self, RngExt};
use std::borrow::Cow;
use std::cell::Cell;
use std::convert::TryInto;
use std::ffi::CString;
use std::fmt::{self, Debug, Formatter};
use std::io;
use std::mem;
use std::ops::{Deref, Range};
use std::ptr;
use std::slice;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;
use thiserror::Error;

mod mach_sys;

#[cfg(test)]
mod tests;

/// The size that we preallocate on the stack to receive messages. If the message is larger than
/// this, we retry and spill to the heap.
const SMALL_MESSAGE_SIZE: usize = 4096;

/// The largest message there can be. The receiver copies it, so there has to be a limit.
const MAX_MESSAGE_SIZE: usize = 1 << 30;

pub fn set_bootstrap_prefix(prefix: impl Into<String>) {
    BOOTSTRAP_PREFIX
        .set(prefix.into())
        .expect("set_bootstrap_prefix can only be called once")
}

/// A string to prepend to our bootstrap ports.
pub(crate) static BOOTSTRAP_PREFIX: OnceLock<String> = OnceLock::new();

const BOOTSTRAP_NAME_IN_USE: kern_return_t = 1101;
const BOOTSTRAP_SUCCESS: kern_return_t = 0;
const KERN_NOT_IN_SET: kern_return_t = 12;
const KERN_INVALID_NAME: kern_return_t = 15;
const KERN_INVALID_RIGHT: kern_return_t = 17;
const KERN_INVALID_VALUE: kern_return_t = 18;
const KERN_UREFS_OVERFLOW: kern_return_t = 19;
const KERN_INVALID_CAPABILITY: kern_return_t = 20;
const KERN_SUCCESS: kern_return_t = 0;
const KERN_NO_SPACE: kern_return_t = 3;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x80000000;
const MACH_MSG_IPC_KERNEL: kern_return_t = 0x00000800;
/// The details that the kernel adds to some errors.
const MACH_MSG_MASK: kern_return_t = 0x00003e00;
const MACH_MSG_GUARDED_PORT_DESCRIPTOR: u32 = 4;
const MACH_MSG_IPC_SPACE: kern_return_t = 0x00002000;
const MACH_MSG_OOL_DESCRIPTOR: u32 = 1;
const MACH_MSG_OOL_PORTS_DESCRIPTOR: u32 = 2;
const MACH_MSG_OOL_VOLATILE_DESCRIPTOR: u32 = 3;
const MACH_MSG_PORT_DESCRIPTOR: u32 = 0;
const MACH_MSG_SUCCESS: kern_return_t = 0;
const MACH_MSG_TIMEOUT_NONE: mach_msg_timeout_t = 0;
const MACH_MSG_TYPE_COPY_SEND: u8 = 19;
const MACH_MSG_TYPE_MAKE_SEND: u8 = 20;
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u8 = 21;
const MACH_MSG_TYPE_PORT_RECEIVE: u32 = MACH_MSG_TYPE_MOVE_RECEIVE;
const MACH_MSG_TYPE_PORT_SEND_ONCE: u32 = 18;
const MACH_MSG_TYPE_MOVE_RECEIVE: u32 = 16;
const MACH_MSG_TYPE_MOVE_SEND: u32 = 17;
const MACH_MSG_TYPE_PORT_SEND: u32 = MACH_MSG_TYPE_MOVE_SEND;
const MACH_MSG_VIRTUAL_COPY: c_uint = 1;
const MACH_MSG_VM_KERNEL: kern_return_t = 0x00000400;
const MACH_MSG_VM_SPACE: kern_return_t = 0x00001000;
const MACH_NOTIFY_FIRST: i32 = 64;
const MACH_NOTIFY_NO_SENDERS: i32 = MACH_NOTIFY_FIRST + 6;
const MACH_PORT_LIMITS_INFO: i32 = 1;
const MACH_PORT_DEAD: mach_port_t = !0;
const MACH_PORT_NULL: mach_port_t = 0;
const MACH_PORT_QLIMIT_LARGE: mach_port_msgcount_t = 1024;
const MACH_PORT_QLIMIT_MAX: mach_port_msgcount_t = MACH_PORT_QLIMIT_LARGE;
const MACH_PORT_RIGHT_PORT_SET: mach_port_right_t = 3;
const MACH_PORT_RIGHT_RECEIVE: mach_port_right_t = 1;
const MACH_PORT_RIGHT_SEND: mach_port_right_t = 0;
const MACH_PORT_TYPE_DEAD_NAME: u32 = 1 << 20;
const MACH_PORT_TYPE_RECEIVE: u32 = 1 << 17;
const MACH_RCV_BODY_ERROR: kern_return_t = 0x1000400c;
const MACH_RCV_HEADER_ERROR: kern_return_t = 0x1000400b;
const MACH_RCV_INTERRUPTED: kern_return_t = 0x10004005;
const MACH_RCV_INVALID_DATA: kern_return_t = 0x10004008;
const MACH_RCV_INVALID_NAME: kern_return_t = 0x10004002;
const MACH_RCV_INVALID_NOTIFY: kern_return_t = 0x10004007;
const MACH_RCV_INVALID_TRAILER: kern_return_t = 0x1000400f;
const MACH_RCV_INVALID_TYPE: kern_return_t = 0x1000400d;
const MACH_RCV_IN_PROGRESS: kern_return_t = 0x10004001;
const MACH_RCV_IN_PROGRESS_TIMED: kern_return_t = 0x10004011;
const MACH_RCV_IN_SET: kern_return_t = 0x1000400a;
const MACH_RCV_LARGE: i32 = 4;
const MACH_RCV_MSG: i32 = 2;
const MACH_RCV_PORT_CHANGED: kern_return_t = 0x10004006;
const MACH_RCV_PORT_DIED: kern_return_t = 0x10004009;
const MACH_RCV_SCATTER_SMALL: kern_return_t = 0x1000400e;
const MACH_RCV_TIMED_OUT: kern_return_t = 0x10004003;
const MACH_RCV_TIMEOUT: i32 = 0x100;
/// Asks the kernel to add which process sent a message.
const MACH_RCV_TRAILER_AUDIT: i32 = 3 << 24;
const MACH_RCV_TOO_LARGE: kern_return_t = 0x10004004;
const MACH_SEND_INTERRUPTED: kern_return_t = 0x10000007;
const MACH_SEND_INVALID_DATA: kern_return_t = 0x10000002;
const MACH_SEND_INVALID_DEST: kern_return_t = 0x10000003;
const MACH_SEND_INVALID_HEADER: kern_return_t = 0x10000010;
const MACH_SEND_INVALID_MEMORY: kern_return_t = 0x1000000c;
const MACH_SEND_INVALID_NOTIFY: kern_return_t = 0x1000000b;
const MACH_SEND_INVALID_REPLY: kern_return_t = 0x10000009;
const MACH_SEND_INVALID_RIGHT: kern_return_t = 0x1000000a;
const MACH_SEND_INVALID_RT_OOL_SIZE: kern_return_t = 0x10000015;
const MACH_SEND_INVALID_TRAILER: kern_return_t = 0x10000011;
const MACH_SEND_INVALID_TYPE: kern_return_t = 0x1000000f;
const MACH_SEND_INVALID_VOUCHER: kern_return_t = 0x10000005;
const MACH_SEND_IN_PROGRESS: kern_return_t = 0x10000001;
const MACH_SEND_MSG: i32 = 1;
const MACH_SEND_MSG_TOO_SMALL: kern_return_t = 0x10000008;
const MACH_SEND_NO_BUFFER: kern_return_t = 0x1000000d;
const MACH_SEND_TIMEOUT: i32 = 0x10;
const MACH_SEND_TIMED_OUT: kern_return_t = 0x10000004;
const MACH_SEND_TOO_LARGE: kern_return_t = 0x1000000e;
const TASK_BOOTSTRAP_PORT: i32 = 4;
const VM_INHERIT_SHARE: vm_inherit_t = 0;

#[allow(non_camel_case_types)]
type name_t = *const c_char;

#[derive(Debug, Error)]
pub enum OsTrySelectError {
    #[error("Error in IO: {0}.")]
    IoError(#[from] MachError),
    #[error("No messages were received and no disconnections occurred.")]
    Empty,
}

pub fn channel() -> Result<(OsIpcSender, OsIpcReceiver), MachError> {
    let receiver = OsIpcReceiver::new()?;
    let mut sender = receiver.sender()?;
    sender.receiver_stays_here = send_queue::new_receiver_stays_here();
    receiver.request_no_senders_notification()?;
    Ok((sender, receiver))
}

#[derive(Debug)]
pub struct OsIpcReceiver {
    port: Cell<mach_port_t>,
}

impl Drop for OsIpcReceiver {
    fn drop(&mut self) {
        let port = self.port.get();
        if port != MACH_PORT_NULL {
            mach_port_mod_release(port, MACH_PORT_RIGHT_RECEIVE).unwrap();
        }
    }
}

fn mach_port_allocate(right: mach_port_right_t) -> Result<mach_port_t, KernelError> {
    let mut port: mach_port_t = 0;
    let os_result = unsafe { mach_sys::mach_port_allocate(mach_task_self(), right, &mut port) };
    if os_result == KERN_SUCCESS {
        return Ok(port);
    }
    Err(os_result.into())
}

fn mach_port_mod_addref(port: mach_port_t, right: mach_port_right_t) -> Result<(), KernelError> {
    let err = unsafe { mach_sys::mach_port_mod_refs(mach_task_self(), port, right, 1) };
    if err == KERN_SUCCESS {
        return Ok(());
    }
    Err(err.into())
}

fn mach_port_mod_release(port: mach_port_t, right: mach_port_right_t) -> Result<(), KernelError> {
    let err = unsafe { mach_sys::mach_port_mod_refs(mach_task_self(), port, right, -1) };
    if err == KERN_SUCCESS {
        return Ok(());
    }
    Err(err.into())
}

fn mach_port_move_member(port: mach_port_t, set: mach_port_t) -> Result<(), KernelError> {
    let error = unsafe { mach_sys::mach_port_move_member(mach_task_self(), port, set) };
    if error == KERN_SUCCESS {
        return Ok(());
    }
    Err(error.into())
}

fn mach_port_extract_right(
    port: mach_port_t,
    message_type: mach_msg_type_name_t,
) -> Result<(mach_port_t, mach_msg_type_name_t), KernelError> {
    let (mut right, mut acquired_right) = (0, 0);
    let error = unsafe {
        mach_sys::mach_port_extract_right(
            mach_task_self(),
            port,
            message_type,
            &mut right,
            &mut acquired_right,
        )
    };
    if error == KERN_SUCCESS {
        return Ok((right, acquired_right));
    }
    Err(error.into())
}

impl OsIpcReceiver {
    fn new() -> Result<OsIpcReceiver, MachError> {
        let port = mach_port_allocate(MACH_PORT_RIGHT_RECEIVE)?;
        let limits = mach_port_limits_t {
            mpl_qlimit: MACH_PORT_QLIMIT_MAX,
        };
        let os_result = unsafe {
            mach_sys::mach_port_set_attributes(
                mach_task_self(),
                port,
                MACH_PORT_LIMITS_INFO,
                &limits as *const mach_port_limits_t as *mut i32,
                1,
            )
        };
        if os_result == KERN_SUCCESS {
            Ok(OsIpcReceiver::from_name(port))
        } else {
            Err(KernelError::from(os_result).into())
        }
    }

    fn from_name(port: mach_port_t) -> OsIpcReceiver {
        OsIpcReceiver {
            port: Cell::new(port),
        }
    }

    fn extract_port(&self) -> mach_port_t {
        let port = self.port.get();
        debug_assert!(port != MACH_PORT_NULL);
        port
    }

    fn consume_port(&self) -> mach_port_t {
        let port = self.extract_port();
        self.port.set(MACH_PORT_NULL);
        port
    }

    pub fn consume(&self) -> OsIpcReceiver {
        OsIpcReceiver::from_name(self.consume_port())
    }

    fn sender(&self) -> Result<OsIpcSender, MachError> {
        let port = self.port.get();
        debug_assert!(port != MACH_PORT_NULL);
        let (right, acquired_right) =
            mach_port_extract_right(port, MACH_MSG_TYPE_MAKE_SEND as u32)?;
        debug_assert!(acquired_right == MACH_MSG_TYPE_PORT_SEND);
        Ok(OsIpcSender {
            port: right,
            receiver_stays_here: true,
        })
    }

    fn register_bootstrap_name(&self) -> Result<(u32, String), MachError> {
        let port = self.port.get();
        debug_assert!(port != MACH_PORT_NULL);
        unsafe {
            let mut bootstrap_port = 0;
            let os_result = mach_sys::task_get_special_port(
                mach_task_self(),
                TASK_BOOTSTRAP_PORT,
                &mut bootstrap_port,
            );
            if os_result != KERN_SUCCESS {
                return Err(KernelError::from(os_result).into());
            }

            let (right, acquired_right) =
                mach_port_extract_right(port, MACH_MSG_TYPE_MAKE_SEND as u32)?;
            debug_assert!(acquired_right == MACH_MSG_TYPE_PORT_SEND);

            let mut os_result;
            let mut name;
            loop {
                name = format!(
                    "{}{}",
                    BOOTSTRAP_PREFIX
                        .get()
                        .map(AsRef::as_ref)
                        .unwrap_or_else(|| "org.rust-lang.ipc-channel."),
                    rand::rng().random::<i64>()
                );
                let c_name = CString::new(name.clone()).unwrap();
                os_result = bootstrap_register2(bootstrap_port, c_name.as_ptr(), right, 0);
                if os_result == BOOTSTRAP_NAME_IN_USE {
                    continue;
                }
                if os_result != BOOTSTRAP_SUCCESS {
                    return Err(MachError::from(os_result));
                }
                break;
            }
            Ok((right, name))
        }
    }

    fn unregister_global_name(name: String) -> Result<(), MachError> {
        unsafe {
            let mut bootstrap_port = 0;
            let os_result = mach_sys::task_get_special_port(
                mach_task_self(),
                TASK_BOOTSTRAP_PORT,
                &mut bootstrap_port,
            );
            if os_result != KERN_SUCCESS {
                return Err(KernelError::from(os_result).into());
            }

            let c_name = CString::new(name).unwrap();
            let os_result = bootstrap_register2(bootstrap_port, c_name.as_ptr(), MACH_PORT_NULL, 0);
            if os_result == BOOTSTRAP_SUCCESS {
                Ok(())
            } else {
                Err(MachError::from(os_result))
            }
        }
    }

    fn request_no_senders_notification(&self) -> Result<(), MachError> {
        let port = self.port.get();
        debug_assert!(port != MACH_PORT_NULL);
        unsafe {
            let os_result = mach_sys::mach_port_request_notification(
                mach_task_self(),
                port,
                MACH_NOTIFY_NO_SENDERS,
                0,
                port,
                MACH_MSG_TYPE_MAKE_SEND_ONCE as u32,
                &mut 0,
            );
            if os_result != KERN_SUCCESS {
                return Err(KernelError::from(os_result).into());
            }
        }
        Ok(())
    }

    fn recv_with_blocking_mode(
        &self,
        blocking_mode: BlockingMode,
    ) -> Result<IpcMessage, MachError> {
        select(self.port.get(), blocking_mode).and_then(|result| match result {
            OsIpcSelectionResult::DataReceived(_, ipc_message) => Ok(ipc_message),
            OsIpcSelectionResult::ChannelClosed(_) => Err(MachError::from(MACH_NOTIFY_NO_SENDERS)),
        })
    }

    pub fn recv(&self) -> Result<IpcMessage, MachError> {
        self.recv_with_blocking_mode(BlockingMode::Blocking)
    }

    pub fn try_recv(&self) -> Result<IpcMessage, MachError> {
        self.recv_with_blocking_mode(BlockingMode::Nonblocking)
    }

    pub fn try_recv_timeout(&self, duration: Duration) -> Result<IpcMessage, MachError> {
        self.recv_with_blocking_mode(BlockingMode::Timeout(duration))
    }
}

enum SendData<'a> {
    Inline(&'a [u8]),
    OutOfLine(Option<OsIpcSharedMemory>),
}

static MAX_INLINE_SIZE: RwLock<usize> = RwLock::new(usize::MAX);

impl<'a> From<&'a [u8]> for SendData<'a> {
    fn from(data: &'a [u8]) -> SendData<'a> {
        let max_inline_size = *MAX_INLINE_SIZE.read().unwrap();
        if data.len() >= max_inline_size {
            // Convert the data payload into a shared memory region to avoid exceeding
            // any message size limits.
            SendData::OutOfLine(Some(OsIpcSharedMemory::from_bytes(data)))
        } else {
            SendData::Inline(data)
        }
    }
}

impl SendData<'_> {
    fn take_shared_memory(&mut self) -> Option<OsIpcSharedMemory> {
        match *self {
            SendData::Inline(_) => None,
            SendData::OutOfLine(ref mut data) => data.take(),
        }
    }

    fn is_inline(&self) -> bool {
        match *self {
            SendData::Inline(_) => true,
            SendData::OutOfLine(_) => false,
        }
    }

    fn inline_data(&self) -> &[u8] {
        match *self {
            SendData::Inline(data) => data,
            SendData::OutOfLine(_) => &[],
        }
    }
}

#[derive(Debug)]
pub struct OsIpcSender {
    port: mach_port_t,
    /// False if it came in a message, or if the receiver is for another process.
    receiver_stays_here: bool,
}

impl Drop for OsIpcSender {
    fn drop(&mut self) {
        if self.port == MACH_PORT_NULL {
            return;
        }
        // This fails if another process sent us this port so often that it can't be counted anymore.
        unsafe { mach_port_deallocate(mach_task_self(), self.port) };
    }
}

impl Clone for OsIpcSender {
    fn clone(&self) -> OsIpcSender {
        let mut cloned_port = self.port;
        if cloned_port != MACH_PORT_NULL {
            match mach_port_mod_addref(cloned_port, MACH_PORT_RIGHT_SEND) {
                Ok(()) => (),
                // The receiver is gone, or another process sent us this port so often that it
                // can't be counted anymore. Sending with the clone fails.
                Err(_) => cloned_port = MACH_PORT_NULL,
            }
        }
        OsIpcSender {
            port: cloned_port,
            receiver_stays_here: self.receiver_stays_here,
        }
    }
}

impl OsIpcSender {
    fn from_name(port: mach_port_t) -> OsIpcSender {
        OsIpcSender {
            port,
            receiver_stays_here: false,
        }
    }

    pub fn connect(name: String) -> Result<OsIpcSender, MachError> {
        unsafe {
            let mut bootstrap_port = 0;
            let os_result = mach_sys::task_get_special_port(
                mach_task_self(),
                TASK_BOOTSTRAP_PORT,
                &mut bootstrap_port,
            );
            if os_result != KERN_SUCCESS {
                return Err(KernelError::from(os_result).into());
            }

            let mut port = 0;
            let c_name = CString::new(name).unwrap();
            let os_result = bootstrap_look_up(bootstrap_port, c_name.as_ptr(), &mut port);
            if os_result == BOOTSTRAP_SUCCESS {
                Ok(OsIpcSender::from_name(port))
            } else {
                Err(MachError::from(os_result))
            }
        }
    }

    pub fn get_max_fragment_size() -> usize {
        usize::MAX
    }

    pub fn send(
        &self,
        data: &[u8],
        ports: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
    ) -> Result<(), MachError> {
        if data.len() > MAX_MESSAGE_SIZE {
            return Err(MachError::SendTooLarge);
        }
        send_queue::send(
            self,
            OutgoingMessage {
                data: data.into(),
                ports,
                shared_memory_regions,
                returned: None,
            },
        )
    }

    /// Sends a message, and waits while there is no space for it.
    pub(super) fn send_and_wait(&self, message: OutgoingMessage) -> Result<(), MachError> {
        match self.send_with(message, MACH_SEND_MSG) {
            Ok(()) => Ok(()),
            Err(TrySendError::Failed(error)) => Err(error),
            Err(TrySendError::Full(_)) => Err(MachError::SendTimedOut),
        }
    }

    /// Sends a message if there is space for it.
    pub(super) fn try_send<'a>(
        &self,
        message: OutgoingMessage<'a>,
    ) -> Result<(), TrySendError<OutgoingMessage<'a>, MachError>> {
        self.send_with(message, MACH_SEND_MSG | MACH_SEND_TIMEOUT)
    }

    fn send_with<'a>(
        &self,
        mut outgoing: OutgoingMessage<'a>,
        options: i32,
    ) -> Result<(), TrySendError<OutgoingMessage<'a>, MachError>> {
        if let Some(returned) = outgoing.returned.take() {
            return match returned.send_again(options) {
                Ok(()) => Ok(()),
                Err(TrySendError::Failed(error)) => Err(TrySendError::Failed(error)),
                Err(TrySendError::Full(returned)) => {
                    outgoing.returned = Some(returned);
                    Err(TrySendError::Full(outgoing))
                },
            };
        }

        let OutgoingMessage {
            data: original_data,
            ports,
            mut shared_memory_regions,
            ..
        } = outgoing;
        let mut data = SendData::from(&original_data[..]);
        if let Some(data) = data.take_shared_memory() {
            shared_memory_regions.push(data);
        }

        unsafe {
            let size = Message::size_of(&data, ports.len(), shared_memory_regions.len());
            let message = libc::malloc(size as size_t) as *mut Message;
            (*message).header.msgh_bits = (MACH_MSG_TYPE_COPY_SEND as u32) | MACH_MSGH_BITS_COMPLEX;
            (*message).header.msgh_size = size as u32;
            (*message).header.msgh_local_port = MACH_PORT_NULL;
            (*message).header.msgh_remote_port = self.port;
            (*message).header.msgh_id = 0;
            (*message).body.msgh_descriptor_count =
                (ports.len() + shared_memory_regions.len()) as u32;

            let mut port_descriptor_dest = message.offset(1) as *mut mach_msg_port_descriptor_t;
            for outgoing_port in &ports {
                (*port_descriptor_dest).name = outgoing_port.port();
                (*port_descriptor_dest).pad1 = 0;

                (*port_descriptor_dest).set_disposition(match *outgoing_port {
                    OsIpcChannel::Sender(_) => MACH_MSG_TYPE_MOVE_SEND,
                    OsIpcChannel::Receiver(_) => MACH_MSG_TYPE_MOVE_RECEIVE,
                });

                (*port_descriptor_dest).set_type(MACH_MSG_PORT_DESCRIPTOR);
                port_descriptor_dest = port_descriptor_dest.offset(1);
            }

            let mut shared_memory_descriptor_dest =
                port_descriptor_dest as *mut mach_msg_ool_descriptor_t;
            for shared_memory_region in &shared_memory_regions {
                (*shared_memory_descriptor_dest).address =
                    shared_memory_region.as_ptr() as *const c_void as *mut c_void;
                (*shared_memory_descriptor_dest).size = shared_memory_region.len() as u32;
                (*shared_memory_descriptor_dest).set_deallocate(1);
                (*shared_memory_descriptor_dest).set_copy(MACH_MSG_VIRTUAL_COPY);
                (*shared_memory_descriptor_dest).set_type(MACH_MSG_OOL_DESCRIPTOR);
                shared_memory_descriptor_dest = shared_memory_descriptor_dest.offset(1);
            }

            let is_inline_dest = shared_memory_descriptor_dest as *mut bool;
            *is_inline_dest = data.is_inline();
            if data.is_inline() {
                // Zero out the last word for paranoia's sake.
                *((message as *mut u8).offset(size as isize - 4) as *mut u32) = 0;

                let data = data.inline_data();
                let data_size = data.len();
                let padding_start = is_inline_dest.offset(1) as *mut u8;
                let padding_count = Message::payload_padding(padding_start as usize);
                // Zero out padding
                padding_start.write_bytes(0, padding_count);
                let data_size_dest = padding_start.add(padding_count) as *mut usize;
                *data_size_dest = data_size;

                let data_dest = data_size_dest.offset(1) as *mut u8;
                ptr::copy_nonoverlapping(data.as_ptr(), data_dest, data_size);
            }

            let os_result = mach_sys::mach_msg(
                message as *mut _,
                options,
                (*message).header.msgh_size,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            );
            if os_result == MACH_SEND_TIMED_OUT {
                // The kernel has taken the ports and the memory, and gave them back in the same
                // message. So they belong to the message now.
                for outgoing_port in ports {
                    mem::forget(outgoing_port);
                }
                for shared_memory_region in shared_memory_regions {
                    mem::forget(shared_memory_region);
                }
                return Err(TrySendError::Full(OutgoingMessage {
                    data: original_data,
                    ports: vec![],
                    shared_memory_regions: vec![],
                    returned: Some(ReturnedMessage::new(message, size)),
                }));
            }
            libc::free(message as *mut _);
            if os_result == MACH_SEND_TOO_LARGE && data.is_inline() {
                {
                    let mut max_inline_size = MAX_INLINE_SIZE.write().unwrap();
                    let inline_len = original_data.len();
                    if inline_len < *max_inline_size {
                        *max_inline_size = inline_len;
                    }
                }
                let outgoing = OutgoingMessage {
                    data: original_data,
                    ports,
                    shared_memory_regions,
                    returned: None,
                };
                return self.send_with(outgoing, options);
            }
            if os_result != MACH_MSG_SUCCESS {
                return Err(TrySendError::Failed(MachError::from(os_result)));
            }
            for outgoing_port in ports {
                mem::forget(outgoing_port);
            }
            for shared_memory_region in shared_memory_regions {
                mem::forget(shared_memory_region);
            }
            Ok(())
        }
    }

    /// A number for this channel, which all of its senders in this process have in common.
    pub(super) fn channel_id(&self) -> Result<u64, MachError> {
        Ok(self.port.into())
    }

    pub(super) fn receiver_is_here(&self) -> bool {
        self.receiver_stays_here && self.port_type() & MACH_PORT_TYPE_RECEIVE != 0
    }

    pub(super) fn receiver_is_gone(&self) -> bool {
        let port_type = self.port_type();
        port_type == 0 || port_type & MACH_PORT_TYPE_DEAD_NAME != 0
    }

    /// Which rights this process has to the port.
    fn port_type(&self) -> u32 {
        let mut port_type = 0;
        // SAFETY: `port_type` can hold the result.
        unsafe { mach_sys::mach_port_type(mach_task_self(), self.port, &mut port_type) };
        port_type
    }
}

/// A message on its way to a port.
pub struct OutgoingMessage<'a> {
    data: Cow<'a, [u8]>,
    ports: Vec<OsIpcChannel>,
    shared_memory_regions: Vec<OsIpcSharedMemory>,
    /// The complete message, if there was no space for it before.
    returned: Option<ReturnedMessage>,
}

impl OutgoingMessage<'_> {
    /// How much memory and other resources this holds, roughly, in bytes.
    pub(super) fn weight(&self) -> usize {
        let returned = self.returned.as_ref().map_or(0, |returned| returned.weight);
        let shared: usize = self
            .shared_memory_regions
            .iter()
            .map(|region| region.len())
            .sum();
        let ports = self.ports.len() + self.shared_memory_regions.len();
        self.data.len() + shared + ports * send_queue::WEIGHT_OF_CHANNEL + returned
    }

    pub(super) fn into_owned(self) -> OutgoingMessage<'static> {
        // A returned message has its own copy of the data.
        let data = match self.returned {
            Some(_) => Vec::new(),
            None => self.data.into_owned(),
        };
        OutgoingMessage {
            data: data.into(),
            ports: self.ports,
            shared_memory_regions: self.shared_memory_regions,
            returned: self.returned,
        }
    }
}

/// A message that the kernel gave back. It looks like one that was received, so the ports and the
/// memory in it belong to this process, and it can be sent as it is.
struct ReturnedMessage {
    message: *mut Message,
    size: usize,
    weight: usize,
}

// SAFETY: nothing else has the pointer.
unsafe impl Send for ReturnedMessage {}

impl ReturnedMessage {
    /// # Safety
    ///
    /// The kernel must have returned the message, and it must have been allocated with `malloc`
    /// in this size.
    unsafe fn new(message: *mut Message, size: usize) -> ReturnedMessage {
        let mut returned = ReturnedMessage {
            message,
            size,
            weight: size,
        };
        // Sending takes the memory away from this process, as it did the first time.
        mark_regions_for_deallocation(returned.bytes());
        if let Some(parsed) = parse_message(returned.bytes()) {
            let shared: usize = parsed
                .shared_memory_regions
                .iter()
                .map(|region| region.1)
                .sum();
            let ports = parsed.ports.len() + parsed.shared_memory_regions.len();
            returned.weight += shared + ports * send_queue::WEIGHT_OF_CHANNEL;
            if let ReceivedPayload::OutOfLine(_, size) = parsed.payload {
                returned.weight += size;
            }
        }
        returned
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the message has this size, and nothing else has the pointer.
        unsafe { slice::from_raw_parts_mut(self.message as *mut u8, self.size) }
    }

    fn send_again(mut self, options: i32) -> Result<(), TrySendError<ReturnedMessage, MachError>> {
        // SAFETY: the message is complete.
        let os_result = unsafe {
            mach_sys::mach_msg(
                self.message as *mut _,
                options,
                self.size as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        match os_result {
            MACH_MSG_SUCCESS => {
                // The ports and the memory are gone, so only free the message itself.
                unsafe { libc::free(self.message as *mut _) };
                mem::forget(self);
                Ok(())
            },
            MACH_SEND_TIMED_OUT => {
                mark_regions_for_deallocation(self.bytes());
                Err(TrySendError::Full(self))
            },
            error => Err(TrySendError::Failed(MachError::from(error))),
        }
    }
}

impl Drop for ReturnedMessage {
    fn drop(&mut self) {
        // SAFETY: the message looks like a received one, and is not used afterwards.
        unsafe {
            destroy_message(self.bytes());
            libc::free(self.message as *mut _);
        }
    }
}

pub enum OsIpcChannel {
    Sender(OsIpcSender),
    Receiver(OsIpcReceiver),
}

impl OsIpcChannel {
    fn port(&self) -> mach_port_t {
        match *self {
            OsIpcChannel::Sender(ref sender) => sender.port,
            OsIpcChannel::Receiver(ref receiver) => receiver.port.get(),
        }
    }
}

#[derive(Debug)]
pub struct OsOpaqueIpcChannel {
    port: mach_port_t,
    /// Which right to the port this is.
    right: u32,
}

impl Drop for OsOpaqueIpcChannel {
    fn drop(&mut self) {
        // Another process decides how many channels it sends, so there can be some that the
        // message doesn't use.
        if self.right == MACH_MSG_TYPE_PORT_RECEIVE {
            let _ = mach_port_mod_release(self.port, MACH_PORT_RIGHT_RECEIVE);
        } else {
            unsafe { mach_port_deallocate(mach_task_self(), self.port) };
        }
    }
}

impl OsOpaqueIpcChannel {
    /// `None` if this isn't a sender, or has already been taken.
    pub fn to_sender(&mut self) -> Option<OsIpcSender> {
        if self.port == MACH_PORT_NULL || self.right != MACH_MSG_TYPE_PORT_SEND {
            return None;
        }
        // This is a name for all ports that were gone before they arrived.
        let port = match self.take_port() {
            MACH_PORT_DEAD => MACH_PORT_NULL,
            port => port,
        };
        Some(OsIpcSender::from_name(port))
    }

    /// `None` if this isn't a receiver, or has already been taken.
    pub fn to_receiver(&mut self) -> Option<OsIpcReceiver> {
        if matches!(self.port, MACH_PORT_NULL | MACH_PORT_DEAD)
            || self.right != MACH_MSG_TYPE_PORT_RECEIVE
        {
            return None;
        }
        Some(OsIpcReceiver::from_name(self.take_port()))
    }

    fn take_port(&mut self) -> mach_port_t {
        mem::replace(&mut self.port, MACH_PORT_NULL)
    }
}

pub struct OsIpcReceiverSet {
    port: mach_port_t,
    ports: Vec<OsIpcReceiver>,
}

impl OsIpcReceiverSet {
    pub fn new() -> Result<OsIpcReceiverSet, MachError> {
        let port = mach_port_allocate(MACH_PORT_RIGHT_PORT_SET)?;
        Ok(OsIpcReceiverSet {
            port,
            ports: vec![],
        })
    }

    pub fn add(&mut self, receiver: OsIpcReceiver) -> Result<u64, MachError> {
        let receiver_port = receiver.extract_port();
        mach_port_move_member(receiver_port, self.port)?;
        self.ports.push(receiver);
        Ok(receiver_port as u64)
    }

    pub fn remove(&mut self, id: u64) -> Option<OsIpcReceiver> {
        let index = self
            .ports
            .iter()
            .position(|port| port.extract_port() as u64 == id)?;
        mach_port_move_member(self.ports[index].extract_port(), MACH_PORT_NULL).ok()?;
        Some(self.ports.swap_remove(index))
    }

    /// Other channels have to go on after a malformed message, so it is skipped.
    fn select_well_formed(
        &self,
        blocking_mode: BlockingMode,
    ) -> Result<OsIpcSelectionResult, MachError> {
        loop {
            match select(self.port, blocking_mode) {
                Err(MachError::RcvMalformedMessage) => {},
                result => return result,
            }
        }
    }

    pub fn select(&mut self) -> Result<Vec<OsIpcSelectionResult>, MachError> {
        let result = self.select_well_formed(BlockingMode::Blocking);
        self.selection_results(result).map_err(|e| {
            if let OsTrySelectError::IoError(e) = e {
                e
            } else {
                panic!("Blocking select produced RcvTimedOut")
            }
        })
    }

    pub fn try_select(&mut self) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        let result = self.select_well_formed(BlockingMode::Nonblocking);
        self.selection_results(result)
    }

    pub fn try_select_timeout(
        &mut self,
        duration: Duration,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        let result = self.select_well_formed(BlockingMode::Timeout(duration));
        self.selection_results(result)
    }

    fn selection_results(
        &mut self,
        result: Result<OsIpcSelectionResult, MachError>,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        if let Ok(OsIpcSelectionResult::ChannelClosed(mach_port)) = result {
            let index = self
                .ports
                .iter()
                .position(|port| port.extract_port() as u64 == mach_port)
                .expect("Port must be present for error to occur");
            let _ = self.ports.swap_remove(index);
        } else if let Err(MachError::RcvTimedOut) = result {
            return Err(OsTrySelectError::Empty);
        }
        result
            .map(|result| vec![result])
            .map_err(OsTrySelectError::IoError)
    }
}

impl Drop for OsIpcReceiverSet {
    fn drop(&mut self) {
        mach_port_mod_release(self.port, MACH_PORT_RIGHT_PORT_SET).unwrap();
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

#[derive(Copy, Clone)]
enum BlockingMode {
    Blocking,
    Nonblocking,
    Timeout(Duration),
}

fn select(
    port: mach_port_t,
    blocking_mode: BlockingMode,
) -> Result<OsIpcSelectionResult, MachError> {
    select_from(port, blocking_mode, None)
}

/// With a process id, a message from another process counts as malformed.
fn select_from(
    port: mach_port_t,
    blocking_mode: BlockingMode,
    process_id: Option<u32>,
) -> Result<OsIpcSelectionResult, MachError> {
    debug_assert!(port != MACH_PORT_NULL);
    unsafe {
        let mut buffer = [0; SMALL_MESSAGE_SIZE];
        let mut buffer_len = SMALL_MESSAGE_SIZE;
        let mut allocated_buffer = None;
        setup_receive_buffer(&mut buffer, port);
        let mut message = &mut buffer[0] as *mut _ as *mut Message;
        let (flags, timeout) = match blocking_mode {
            BlockingMode::Blocking => (MACH_RCV_MSG | MACH_RCV_LARGE, MACH_MSG_TIMEOUT_NONE),
            BlockingMode::Nonblocking => (MACH_RCV_MSG | MACH_RCV_LARGE | MACH_RCV_TIMEOUT, 0),
            BlockingMode::Timeout(duration) => duration
                .as_millis()
                .try_into()
                .map(|ms| (MACH_RCV_MSG | MACH_RCV_LARGE | MACH_RCV_TIMEOUT, ms))
                .unwrap_or((MACH_RCV_MSG | MACH_RCV_LARGE, MACH_MSG_TIMEOUT_NONE)),
        };
        let flags = match process_id {
            Some(_) => flags | MACH_RCV_TRAILER_AUDIT,
            None => flags,
        };
        match mach_sys::mach_msg(
            message as *mut _,
            flags,
            0,
            (*message).header.msgh_size,
            port,
            timeout,
            MACH_PORT_NULL,
        ) {
            MACH_RCV_TOO_LARGE => {
                let max_trailer_size =
                    mem::size_of::<mach_sys::mach_msg_max_trailer_t>() as mach_sys::mach_msg_size_t;
                // the actual size gets written into msgh_size by the kernel
                let mut actual_size = (*message).header.msgh_size + max_trailer_size;
                loop {
                    allocated_buffer = Some(libc::malloc(actual_size as size_t));
                    buffer_len = actual_size as usize;
                    setup_receive_buffer(
                        slice::from_raw_parts_mut(
                            allocated_buffer.unwrap() as *mut u8,
                            actual_size as usize,
                        ),
                        port,
                    );
                    message = allocated_buffer.unwrap() as *mut Message;
                    match mach_sys::mach_msg(
                        message as *mut _,
                        flags,
                        0,
                        actual_size,
                        port,
                        timeout,
                        MACH_PORT_NULL,
                    ) {
                        MACH_MSG_SUCCESS => break,
                        MACH_RCV_TOO_LARGE => {
                            actual_size = (*message).header.msgh_size + max_trailer_size;
                            libc::free(allocated_buffer.unwrap() as *mut _);
                            continue;
                        },
                        os_result => {
                            libc::free(allocated_buffer.unwrap() as *mut _);
                            return Err(receive_error(os_result));
                        },
                    }
                }
            },
            MACH_MSG_SUCCESS => {},
            os_result => return Err(receive_error(os_result)),
        }

        let local_port = (*message).header.msgh_local_port;
        // Only the kernel has the kind of right that the notification comes with. Other processes
        // can send a message with the same number, which would close a channel they share.
        let right = ((*message).header.msgh_bits >> 8) & 0x1f;
        if (*message).header.msgh_id == MACH_NOTIFY_NO_SENDERS
            && right == MACH_MSG_TYPE_PORT_SEND_ONCE
        {
            return Ok(OsIpcSelectionResult::ChannelClosed(local_port as u64));
        }

        // SAFETY: a successful receive wrote the `msgh_size`-byte message into
        // the `buffer_len`-byte buffer; `min` is defensive.
        let message_size = ((*message).header.msgh_size as usize).min(buffer_len);
        let message_bytes = slice::from_raw_parts(message as *const u8, message_size);
        // The kernel puts its trailer after the message.
        let received = slice::from_raw_parts(message as *const u8, buffer_len);
        let is_expected = process_id.is_none_or(|id| sender_of(received, message_size) == Some(id));
        let Some(parsed) =
            parse_message(message_bytes).filter(|parsed| is_expected && !parsed.has_files())
        else {
            // SAFETY: the buffer holds the message just received, which is not
            // used after this.
            destroy_message(slice::from_raw_parts_mut(message as *mut u8, message_size));
            if let Some(allocated_buffer) = allocated_buffer {
                libc::free(allocated_buffer)
            }
            return Err(MachError::RcvMalformedMessage);
        };

        let ports = parsed
            .ports
            .into_iter()
            .map(|(port, right)| OsOpaqueIpcChannel { port, right })
            .collect();
        let shared_memory_regions = parsed
            .shared_memory_regions
            .into_iter()
            .map(|(address, size)| OsIpcSharedMemory::from_raw_parts(address, size))
            .collect();
        let payload = match parsed.payload {
            ReceivedPayload::Inline(range) => message_bytes[range].to_vec(),
            ReceivedPayload::OutOfLine(address, size) => {
                OsIpcSharedMemory::from_raw_parts(address, size).to_vec()
            },
        };

        if let Some(allocated_buffer) = allocated_buffer {
            libc::free(allocated_buffer)
        }

        Ok(OsIpcSelectionResult::DataReceived(
            local_port as u64,
            IpcMessage::new(payload, ports, shared_memory_regions),
        ))
    }
}

/// The id of the process that sent a message, from the trailer that starts after `size` bytes.
fn sender_of(received: &[u8], size: usize) -> Option<u32> {
    // SAFETY: the trailer is made of integers.
    let trailer: mach_sys::mach_msg_audit_trailer_t =
        unsafe { read_at(received, size.next_multiple_of(4)) }?;
    // The sixth number is the process id, as in `audit_token_to_pid`.
    let is_complete = trailer.msgh_trailer_size as usize >= mem::size_of_val(&trailer);
    is_complete.then_some(trailer.msgh_audit.val[5])
}

/// The error for a failed receive. If the kernel couldn't hand out everything in a message, only
/// that message is lost.
fn receive_error(os_result: mach_msg_return_t) -> MachError {
    match os_result & !MACH_MSG_MASK {
        MACH_RCV_HEADER_ERROR | MACH_RCV_BODY_ERROR => MachError::RcvMalformedMessage,
        _ => MachError::from(os_result),
    }
}

/// The contents of a received message, as found by `parse_message`. Its port
/// names and out-of-line regions leak (payloads included) unless they are
/// wrapped in `OsOpaqueIpcChannel` and `OsIpcSharedMemory`.
struct ParsedMessage {
    /// The name of each port, and the right to it.
    ports: Vec<(mach_port_t, u32)>,
    /// The address and size of each out-of-line region, except the one holding
    /// the payload.
    shared_memory_regions: Vec<(*mut u8, usize)>,
    payload: ReceivedPayload,
}

impl ParsedMessage {
    /// Whether there is a file behind any of the regions. The kernel only checks that the sender
    /// has mapped them, but reading past the end of the file would end this process.
    fn has_files(&self) -> bool {
        let payload = match self.payload {
            ReceivedPayload::OutOfLine(address, size) => Some((address, size)),
            ReceivedPayload::Inline(_) => None,
        };
        self.shared_memory_regions
            .iter()
            .copied()
            .chain(payload)
            .any(|(address, size)| is_file(address as usize, size))
    }
}

/// Whether a file is mapped somewhere in this memory. Also `true` if that isn't known.
fn is_file(mut address: usize, size: usize) -> bool {
    let end = address + size;
    while address < end {
        let (mut length, mut depth) = (0, 0);
        // SAFETY: an all-zero struct of integers is valid.
        let mut info: vm_region_submap_short_info_64 = unsafe { mem::zeroed() };
        let mut count = (mem::size_of_val(&info) / mem::size_of::<c_uint>()) as u32;
        // SAFETY: the pointers are to local variables, and `count` is the size of `info`.
        let result = unsafe {
            mach_sys::vm_region_recurse_64(
                mach_task_self(),
                &mut address,
                &mut length,
                &mut depth,
                &mut info as *mut _ as mach_sys::vm_region_recurse_info_t,
                &mut count,
            )
        };
        if result != KERN_SUCCESS || info.external_pager != 0 {
            return true;
        }
        address += length;
    }
    false
}

enum ReceivedPayload {
    /// The payload's byte range within the message.
    Inline(Range<usize>),
    /// The address and size of the out-of-line region holding the payload.
    OutOfLine(*mut u8, usize),
}

/// Finds the ports, shared memory regions and payload in the `msgh_size` bytes
/// of a received message, or returns `None` if they cannot be read in the
/// layout `OsIpcSender::send` writes. Any task holding a send right can send
/// any bytes, so every read is bounds-checked.
fn parse_message(message: &[u8]) -> Option<ParsedMessage> {
    let mut offset = mem::size_of::<Message>();
    let (mut ports, mut shared_memory_regions) = (Vec::new(), Vec::new());
    for _ in 0..descriptor_count(message)? {
        // SAFETY: every descriptor type starts with the layout of
        // `mach_msg_type_descriptor_t`, which is made of integers.
        let descriptor: mach_msg_type_descriptor_t = unsafe { read_at(message, offset) }?;
        match descriptor.type_() {
            MACH_MSG_PORT_DESCRIPTOR if shared_memory_regions.is_empty() => {
                // SAFETY: the descriptor is made of integers.
                let port: mach_msg_port_descriptor_t = unsafe { read_at(message, offset) }?;
                ports.push((port.name, port.disposition()));
                offset += mem::size_of::<mach_msg_port_descriptor_t>();
            },
            MACH_MSG_OOL_DESCRIPTOR => {
                // SAFETY: the descriptor is made of integers and a raw pointer.
                let region: mach_msg_ool_descriptor_t = unsafe { read_at(message, offset) }?;
                // A large region can cost its sender nothing, but a copy of it does.
                if region.size as usize > MAX_MESSAGE_SIZE {
                    return None;
                }
                shared_memory_regions.push((region.address as *mut u8, region.size as usize));
                offset += mem::size_of::<mach_msg_ool_descriptor_t>();
            },
            _ => return None,
        }
    }

    let has_inline_data = *message.get(offset)?;
    offset += 1;
    let payload = match has_inline_data {
        0 => {
            let (address, size) = shared_memory_regions.pop()?;
            ReceivedPayload::OutOfLine(address, size)
        },
        1 => {
            // `send` pads by address, which gives the same padding as this
            // offset because `malloc` memory is 8-byte aligned.
            offset += Message::payload_padding(offset);
            // SAFETY: any bit pattern is a valid `usize`.
            let payload_size: usize = unsafe { read_at(message, offset) }?;
            let payload_start = offset + mem::size_of::<usize>();
            let payload_end = payload_start.checked_add(payload_size)?;
            if payload_end > message.len() {
                return None;
            }
            ReceivedPayload::Inline(payload_start..payload_end)
        },
        _ => return None,
    };

    Some(ParsedMessage {
        ports,
        shared_memory_regions,
        payload,
    })
}

/// Releases the port rights and out-of-line memory that the kernel moved into
/// this task with a received message.
///
/// # Safety
///
/// `message` must be the `msgh_size` bytes of a message received by this task,
/// and nothing may use its rights or memory afterwards.
unsafe fn destroy_message(message: &mut [u8]) {
    mark_regions_for_deallocation(message);
    // SAFETY: `message` is a received message, as the caller guarantees.
    unsafe { mach_msg_destroy(message.as_mut_ptr() as *mut mach_msg_header_t) };
}

/// Sets the `deallocate` bit of every out-of-line region in a received complex
/// message, port arrays included, and retypes volatile regions as plain ones:
/// `mach_msg_destroy` frees neither volatile regions nor regions without the
/// bit, which the kernel leaves clear on physical copies. Returns `None` if it
/// could not walk every descriptor.
fn mark_regions_for_deallocation(message: &mut [u8]) -> Option<()> {
    let mut offset = mem::size_of::<Message>();
    for _ in 0..descriptor_count(message)? {
        // SAFETY: every descriptor type starts with the layout of
        // `mach_msg_type_descriptor_t`, which is made of integers.
        let descriptor: mach_msg_type_descriptor_t = unsafe { read_at(message, offset) }?;
        offset += match descriptor.type_() {
            MACH_MSG_PORT_DESCRIPTOR => mem::size_of::<mach_msg_port_descriptor_t>(),
            MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                mem::size_of::<mach_msg_guarded_port_descriptor_t>()
            },
            MACH_MSG_OOL_DESCRIPTOR
            | MACH_MSG_OOL_VOLATILE_DESCRIPTOR
            | MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                // SAFETY: the descriptor is made of integers and a raw pointer.
                // An out-of-line ports descriptor has the same layout, with its
                // `deallocate` bit in the same place.
                let mut region: mach_msg_ool_descriptor_t = unsafe { read_at(message, offset) }?;
                region.set_deallocate(1);
                if descriptor.type_() == MACH_MSG_OOL_VOLATILE_DESCRIPTOR {
                    region.set_type(MACH_MSG_OOL_DESCRIPTOR);
                }
                // SAFETY: `read_at` found the descriptor within `message`.
                unsafe {
                    ptr::write_unaligned(
                        message.as_mut_ptr().add(offset) as *mut mach_msg_ool_descriptor_t,
                        region,
                    )
                };
                mem::size_of::<mach_msg_ool_descriptor_t>()
            },
            _ => return None,
        };
    }
    Some(())
}

/// The number of descriptors in a received message, or `None` if its header
/// and descriptor count do not fit or a simple message claims descriptors. Only the descriptors of
/// a complex message are written by the kernel; in a simple message they would
/// be the sender's own bytes.
fn descriptor_count(message: &[u8]) -> Option<u32> {
    // SAFETY: the header is made of integers.
    let header: mach_msg_header_t = unsafe { read_at(message, 0) }?;
    // SAFETY: the body is an integer.
    let body: mach_msg_body_t = unsafe { read_at(message, mem::size_of::<mach_msg_header_t>()) }?;
    if header.msgh_bits & MACH_MSGH_BITS_COMPLEX == 0 && body.msgh_descriptor_count != 0 {
        return None;
    }
    Some(body.msgh_descriptor_count)
}

/// Reads a `T` at `offset` in `bytes`, or returns `None` if it does not fit.
///
/// # Safety
///
/// Every bit pattern must be a valid `T`.
unsafe fn read_at<T: Copy>(bytes: &[u8], offset: usize) -> Option<T> {
    let end = offset.checked_add(mem::size_of::<T>())?;
    if end > bytes.len() {
        return None;
    }
    // SAFETY: `offset..end` is within `bytes`.
    Some(unsafe { ptr::read_unaligned(bytes.as_ptr().add(offset) as *const T) })
}

pub struct OsIpcOneShotServer {
    receiver: OsIpcReceiver,
    name: String,
    registration_port: u32,
}

impl Drop for OsIpcOneShotServer {
    fn drop(&mut self) {
        let _ = OsIpcReceiver::unregister_global_name(std::mem::take(&mut self.name));
        deallocate_mach_port(self.registration_port);
    }
}

impl OsIpcOneShotServer {
    pub fn new() -> Result<(OsIpcOneShotServer, String), MachError> {
        let receiver = OsIpcReceiver::new()?;
        let (registration_port, name) = receiver.register_bootstrap_name()?;
        Ok((
            OsIpcOneShotServer {
                receiver,
                name: name.clone(),
                registration_port,
            },
            name,
        ))
    }

    pub fn accept(self) -> Result<(OsIpcReceiver, IpcMessage), MachError> {
        let ipc_message = self.receiver.recv()?;
        Ok((self.receiver.consume(), ipc_message))
    }

    /// Accepts only the process with this id.
    pub fn accept_from(
        self,
        process_id: u32,
        mut keep_waiting: impl FnMut() -> bool,
    ) -> Result<(OsIpcReceiver, IpcMessage), MachError> {
        let port = self.receiver.extract_port();
        while keep_waiting() {
            match select_from(port, BlockingMode::Timeout(ACCEPT_PAUSE), Some(process_id)) {
                Ok(OsIpcSelectionResult::DataReceived(_, ipc_message)) => {
                    return Ok((self.receiver.consume(), ipc_message));
                },
                Ok(OsIpcSelectionResult::ChannelClosed(_))
                | Err(MachError::RcvMalformedMessage | MachError::RcvTimedOut) => {},
                Err(error) => return Err(error),
            }
        }
        Err(MachError::RcvTimedOut)
    }
}

pub struct OsIpcSharedMemory {
    ptr: *mut u8,
    length: usize,
}

unsafe impl Send for OsIpcSharedMemory {}
unsafe impl Sync for OsIpcSharedMemory {}

impl Drop for OsIpcSharedMemory {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                assert!(
                    mach_sys::vm_deallocate(mach_task_self(), self.ptr as usize, self.length)
                        == KERN_SUCCESS
                );
            }
        }
    }
}

impl Clone for OsIpcSharedMemory {
    fn clone(&self) -> OsIpcSharedMemory {
        let mut address = 0;
        unsafe {
            if !self.ptr.is_null() {
                let err = mach_sys::vm_remap(
                    mach_task_self(),
                    &mut address,
                    self.length,
                    0,
                    1,
                    mach_task_self(),
                    self.ptr as usize,
                    0,
                    &mut 0,
                    &mut 0,
                    VM_INHERIT_SHARE,
                );
                assert!(err == KERN_SUCCESS);
            }
            OsIpcSharedMemory::from_raw_parts(address as *mut u8, self.length)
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
        if self.ptr.is_null() && self.length > 0 {
            panic!("attempted to access a consumed `OsIpcSharedMemory`")
        }
        // An empty region, received or allocated, is at address 0, which
        // `slice::from_raw_parts` does not accept.
        if self.ptr.is_null() {
            return &[];
        }
        unsafe { slice::from_raw_parts(self.ptr, self.length) }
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
        if self.ptr.is_null() && self.length > 0 {
            panic!("attempted to access a consumed `OsIpcSharedMemory`")
        }
        if self.ptr.is_null() {
            return &mut [];
        }
        unsafe { slice::from_raw_parts_mut(self.ptr, self.length) }
    }

    pub fn take(self) -> Option<Vec<u8>> {
        Some((*self).to_vec())
    }
}

impl OsIpcSharedMemory {
    unsafe fn from_raw_parts(ptr: *mut u8, length: usize) -> OsIpcSharedMemory {
        OsIpcSharedMemory { ptr, length }
    }

    pub fn from_byte(byte: u8, length: usize) -> OsIpcSharedMemory {
        unsafe {
            let address = allocate_vm_pages(length);
            for element in slice::from_raw_parts_mut(address, length) {
                *element = byte;
            }
            OsIpcSharedMemory::from_raw_parts(address, length)
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> OsIpcSharedMemory {
        unsafe {
            let address = allocate_vm_pages(bytes.len());
            ptr::copy_nonoverlapping(bytes.as_ptr(), address, bytes.len());
            OsIpcSharedMemory::from_raw_parts(address, bytes.len())
        }
    }
}

unsafe fn allocate_vm_pages(length: usize) -> *mut u8 {
    let mut address = 0;
    let result = mach_sys::vm_allocate(mach_task_self(), &mut address, length, 1);
    if result != KERN_SUCCESS {
        panic!("`vm_allocate()` failed: {}", result);
    }
    address as *mut u8
}

unsafe fn setup_receive_buffer(buffer: &mut [u8], port_name: mach_port_t) {
    let message = buffer.as_mut_ptr() as *mut mach_msg_header_t;
    (*message).msgh_local_port = port_name;
    (*message).msgh_size = buffer.len() as u32
}

unsafe fn mach_task_self() -> mach_port_t {
    mach_task_self_
}

fn deallocate_mach_port(port: mach_port_t) {
    // mach_port_deallocate and mach_port_mod_refs are very similar, except that
    // mach_port_mod_refs returns an error when there are no receivers for the port,
    // causing the sender port to never be deallocated. mach_port_deallocate handles
    // this case correctly and is therefore important to avoid dangling port leaks.
    let err = unsafe { mach_port_deallocate(mach_task_self(), port) };
    if err != KERN_SUCCESS {
        panic!("mach_port_deallocate({}) failed: {:?}", port, err);
    }
}

#[repr(C)]
struct Message {
    header: mach_msg_header_t,
    body: mach_msg_body_t,
}

impl Message {
    fn payload_padding(unaligned: usize) -> usize {
        ((unaligned + 7) & !7) - unaligned // 8 byte alignment
    }

    fn size_of(data: &SendData, port_length: usize, shared_memory_length: usize) -> usize {
        let mut size = mem::size_of::<Message>()
            + mem::size_of::<mach_msg_port_descriptor_t>() * port_length
            + mem::size_of::<mach_msg_ool_descriptor_t>() * shared_memory_length
            + mem::size_of::<bool>();

        if data.is_inline() {
            // rustc panics in debug mode for unaligned accesses.
            // so include padding to start payload at 8-byte aligned address
            size += Self::payload_padding(size);
            size += mem::size_of::<usize>() + data.inline_data().len();
        }

        // Round up to the next 4 bytes; mach_msg_send returns an error for unaligned sizes.
        if (size & 0x3) != 0 {
            size = (size & !0x3) + 4;
        }

        size
    }
}

#[derive(Clone, Copy, Debug, Error, PartialEq)]
pub enum KernelError {
    #[error("Success.")]
    Success,
    #[error("No room in IPC name space for another right.")]
    NoSpace,
    #[error("Name doesn't denote a right in the task.")]
    InvalidName,
    #[error("Name denotes a right, but not an appropiate right.")]
    InvalidRight,
    #[error("Blatant range error.")]
    InvalidValue,
    #[error("The supplied (port) capability is improper.")]
    InvalidCapability,
    #[error("Operation would overflow limit on user-references.")]
    UrefsOverflow,
    #[error("Receive right is not a member of a port set.")]
    NotInSet,
    #[error("Unkown kernel error. {0}.")]
    Unknown(kern_return_t),
}

impl From<kern_return_t> for KernelError {
    fn from(code: kern_return_t) -> KernelError {
        match code {
            KERN_SUCCESS => KernelError::Success,
            KERN_NO_SPACE => KernelError::NoSpace,
            KERN_INVALID_NAME => KernelError::InvalidName,
            KERN_INVALID_RIGHT => KernelError::InvalidRight,
            KERN_INVALID_VALUE => KernelError::InvalidValue,
            KERN_INVALID_CAPABILITY => KernelError::InvalidCapability,
            KERN_UREFS_OVERFLOW => KernelError::UrefsOverflow,
            KERN_NOT_IN_SET => KernelError::NotInSet,
            code => KernelError::Unknown(code),
        }
    }
}

#[derive(Clone, Copy, Debug, Error, PartialEq)]
pub enum MachError {
    Success,
    Kernel(#[from] KernelError),
    IpcSpace,
    VmSpace,
    IpcKernel,
    VmKernel,
    RcvInProgress,
    RcvInvalidName,
    RcvTimedOut,
    RcvTooLarge,
    RcvInterrupted,
    RcvPortChanged,
    RcvInvalidNotify,
    RcvInvalidData,
    RcvPortDied,
    RcvInSet,
    RcvHeaderError,
    RcvBodyError,
    RcvInvalidType,
    RcvScatterSmall,
    RcvInvalidTrailer,
    RcvInProgressTimed,
    /// A received message could not be read in the layout `OsIpcSender::send`
    /// writes. It was discarded, and the error does not close the receiver.
    RcvMalformedMessage,
    NotifyNoSenders,
    SendInterrupted,
    SendInvalidData,
    SendInvalidDest,
    SendInvalidHeader,
    SendInvalidMemory,
    SendInvalidNotify,
    SendInvalidReply,
    SendInvalidRight,
    SendInvalidRtOolSize,
    SendInvalidTrailer,
    SendInvalidType,
    SendInvalidVoucher,
    SendInProgress,
    SendMsgTooSmall,
    SendNoBuffer,
    SendTimedOut,
    SendTooLarge,
    Unknown(mach_msg_return_t),
}

impl MachError {
    /// For channels that `send_queue` gave up.
    pub(super) fn given_up() -> MachError {
        MachError::SendTimedOut
    }

    #[allow(dead_code)]
    pub fn channel_is_closed(&self) -> bool {
        *self == MachError::NotifyNoSenders
    }
}

impl fmt::Display for MachError {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            MachError::Success => write!(fmt, "Success"),
            MachError::Kernel(kernel_error) => fmt::Display::fmt(&kernel_error, fmt),
            MachError::IpcSpace => write!(
                fmt,
                "No room in IPC name space for another capability name."
            ),
            MachError::VmSpace => {
                write!(fmt, "No room in VM address space for out-of-line memory.")
            },
            MachError::IpcKernel => {
                write!(fmt, "Kernel resource shortage handling an IPC capability.")
            },
            MachError::VmKernel => {
                write!(fmt, "Kernel resource shortage handling out-of-line memory.")
            },
            MachError::SendInProgress => {
                write!(fmt, "Thread is waiting to send.  (Internal use only.)")
            },
            MachError::SendInvalidData => write!(fmt, "Bogus in-line data."),
            MachError::SendInvalidDest => write!(fmt, "Bogus destination port."),
            MachError::SendTimedOut => write!(fmt, "Message not sent before timeout expired."),
            MachError::SendInvalidVoucher => write!(fmt, "Bogus voucher port."),
            MachError::SendInterrupted => write!(fmt, "Software interrupt."),
            MachError::SendMsgTooSmall => write!(fmt, "Data doesn't contain a complete message."),
            MachError::SendInvalidReply => write!(fmt, "Bogus reply port."),
            MachError::SendInvalidRight => write!(fmt, "Bogus port rights in the message body."),
            MachError::SendInvalidNotify => write!(fmt, "Bogus notify port argument."),
            MachError::SendInvalidMemory => write!(fmt, "Invalid out-of-line memory pointer."),
            MachError::SendNoBuffer => write!(fmt, "No message buffer is available."),
            MachError::SendTooLarge => write!(fmt, "Send is too large for port"),
            MachError::SendInvalidType => write!(fmt, "Invalid msg-type specification."),
            MachError::SendInvalidHeader => write!(fmt, "A field in the header had a bad value."),
            MachError::SendInvalidTrailer => {
                write!(fmt, "The trailer to be sent does not match kernel format.")
            },
            MachError::SendInvalidRtOolSize => {
                write!(fmt, "compatibility: no longer a returned error")
            },
            MachError::RcvInProgress => {
                write!(fmt, "Thread is waiting for receive.  (Internal use only.)")
            },
            MachError::RcvInvalidName => write!(fmt, "Bogus name for receive port/port-set."),
            MachError::RcvTimedOut => write!(fmt, "Didn't get a message within the timeout value."),
            MachError::RcvTooLarge => {
                write!(fmt, "Message buffer is not large enough for inline data.")
            },
            MachError::RcvInterrupted => write!(fmt, "Software interrupt."),
            MachError::RcvPortChanged => write!(fmt, "compatibility: no longer a returned error"),
            MachError::RcvInvalidNotify => write!(fmt, "Bogus notify port argument."),
            MachError::RcvInvalidData => write!(fmt, "Bogus message buffer for inline data."),
            MachError::RcvPortDied => write!(fmt, "Port/set was sent away/died during receive."),
            MachError::RcvInSet => write!(fmt, "compatibility: no longer a returned error"),
            MachError::RcvHeaderError => {
                write!(fmt, "Error receiving message header.  See special bits.")
            },
            MachError::RcvBodyError => {
                write!(fmt, "Error receiving message body.  See special bits.")
            },
            MachError::RcvInvalidType => {
                write!(fmt, "Invalid msg-type specification in scatter list.")
            },
            MachError::RcvScatterSmall => {
                write!(fmt, "Out-of-line overwrite region is not large enough")
            },
            MachError::RcvInvalidTrailer => write!(
                fmt,
                "trailer type or number of trailer elements not supported"
            ),
            MachError::RcvInProgressTimed => write!(
                fmt,
                "Waiting for receive with timeout. (Internal use only.)"
            ),
            MachError::RcvMalformedMessage => write!(fmt, "Received a malformed message."),
            MachError::NotifyNoSenders => write!(fmt, "No senders exist for this port."),
            MachError::Unknown(mach_error_number) => {
                write!(fmt, "Unknown Mach error: {:x}", mach_error_number)
            },
        }
    }
}

impl From<mach_msg_return_t> for MachError {
    fn from(code: mach_msg_return_t) -> MachError {
        match code {
            MACH_MSG_SUCCESS => MachError::Success,
            MACH_MSG_IPC_KERNEL => MachError::IpcKernel,
            MACH_MSG_IPC_SPACE => MachError::IpcSpace,
            MACH_MSG_VM_KERNEL => MachError::VmKernel,
            MACH_MSG_VM_SPACE => MachError::VmSpace,
            MACH_RCV_BODY_ERROR => MachError::RcvBodyError,
            MACH_RCV_HEADER_ERROR => MachError::RcvHeaderError,
            MACH_RCV_INTERRUPTED => MachError::RcvInterrupted,
            MACH_RCV_INVALID_DATA => MachError::RcvInvalidData,
            MACH_RCV_INVALID_NAME => MachError::RcvInvalidName,
            MACH_RCV_INVALID_NOTIFY => MachError::RcvInvalidNotify,
            MACH_RCV_INVALID_TRAILER => MachError::RcvInvalidTrailer,
            MACH_RCV_INVALID_TYPE => MachError::RcvInvalidType,
            MACH_RCV_IN_PROGRESS => MachError::RcvInProgress,
            MACH_RCV_IN_PROGRESS_TIMED => MachError::RcvInProgressTimed,
            MACH_RCV_IN_SET => MachError::RcvInSet,
            MACH_RCV_PORT_CHANGED => MachError::RcvPortChanged,
            MACH_RCV_PORT_DIED => MachError::RcvPortDied,
            MACH_RCV_SCATTER_SMALL => MachError::RcvScatterSmall,
            MACH_RCV_TIMED_OUT => MachError::RcvTimedOut,
            MACH_RCV_TOO_LARGE => MachError::RcvTooLarge,
            MACH_NOTIFY_NO_SENDERS => MachError::NotifyNoSenders,
            MACH_SEND_INTERRUPTED => MachError::SendInterrupted,
            MACH_SEND_INVALID_DATA => MachError::SendInvalidData,
            MACH_SEND_INVALID_DEST => MachError::SendInvalidDest,
            MACH_SEND_INVALID_HEADER => MachError::SendInvalidHeader,
            MACH_SEND_INVALID_MEMORY => MachError::SendInvalidMemory,
            MACH_SEND_INVALID_NOTIFY => MachError::SendInvalidNotify,
            MACH_SEND_INVALID_REPLY => MachError::SendInvalidReply,
            MACH_SEND_INVALID_RIGHT => MachError::SendInvalidRight,
            MACH_SEND_INVALID_RT_OOL_SIZE => MachError::SendInvalidRtOolSize,
            MACH_SEND_INVALID_TRAILER => MachError::SendInvalidTrailer,
            MACH_SEND_INVALID_TYPE => MachError::SendInvalidType,
            MACH_SEND_INVALID_VOUCHER => MachError::SendInvalidVoucher,
            MACH_SEND_IN_PROGRESS => MachError::SendInProgress,
            MACH_SEND_MSG_TOO_SMALL => MachError::SendMsgTooSmall,
            MACH_SEND_NO_BUFFER => MachError::SendNoBuffer,
            MACH_SEND_TIMED_OUT => MachError::SendTimedOut,
            MACH_SEND_TOO_LARGE => MachError::SendTooLarge,
            code => MachError::Unknown(code),
        }
    }
}

impl From<MachError> for crate::TryRecvError {
    fn from(error: MachError) -> Self {
        match error {
            MachError::NotifyNoSenders => {
                crate::TryRecvError::IpcError(crate::IpcError::Disconnected)
            },
            MachError::RcvTimedOut => crate::TryRecvError::Empty,
            e => crate::TryRecvError::IpcError(crate::IpcError::Io(io::Error::from(e))),
        }
    }
}

impl From<MachError> for crate::IpcError {
    fn from(error: MachError) -> Self {
        match error {
            MachError::NotifyNoSenders => crate::IpcError::Disconnected,
            e => crate::IpcError::Io(io::Error::from(e)),
        }
    }
}

impl From<MachError> for io::Error {
    /// These error descriptions are from `mach/message.h` and `mach/kern_return.h`.
    fn from(mach_error: MachError) -> io::Error {
        let kind = match mach_error {
            MachError::Success => io::ErrorKind::Other,
            MachError::Kernel(KernelError::Success) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::NoSpace) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::InvalidName) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::InvalidRight) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::InvalidValue) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::InvalidCapability) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::UrefsOverflow) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::NotInSet) => io::ErrorKind::Other,
            MachError::Kernel(KernelError::Unknown(_)) => io::ErrorKind::Other,
            MachError::IpcSpace => io::ErrorKind::Other,
            MachError::VmSpace => io::ErrorKind::Other,
            MachError::IpcKernel => io::ErrorKind::Other,
            MachError::VmKernel => io::ErrorKind::Other,
            MachError::SendInProgress => io::ErrorKind::Interrupted,
            MachError::SendInvalidData => io::ErrorKind::InvalidData,
            MachError::SendInvalidDest => io::ErrorKind::NotFound,
            MachError::SendTimedOut => io::ErrorKind::TimedOut,
            MachError::SendInvalidVoucher => io::ErrorKind::NotFound,
            MachError::SendInterrupted => io::ErrorKind::Interrupted,
            MachError::SendMsgTooSmall => io::ErrorKind::InvalidData,
            MachError::SendInvalidReply => io::ErrorKind::InvalidInput,
            MachError::SendInvalidRight => io::ErrorKind::InvalidInput,
            MachError::SendInvalidNotify => io::ErrorKind::InvalidInput,
            MachError::SendInvalidMemory => io::ErrorKind::InvalidInput,
            MachError::SendNoBuffer => io::ErrorKind::Other,
            MachError::SendTooLarge => io::ErrorKind::InvalidData,
            MachError::SendInvalidType => io::ErrorKind::InvalidInput,
            MachError::SendInvalidHeader => io::ErrorKind::InvalidInput,
            MachError::SendInvalidTrailer => io::ErrorKind::InvalidData,
            MachError::SendInvalidRtOolSize => io::ErrorKind::Other,
            MachError::RcvInProgress => io::ErrorKind::Interrupted,
            MachError::RcvInvalidName => io::ErrorKind::InvalidInput,
            MachError::RcvTimedOut => io::ErrorKind::TimedOut,
            MachError::RcvTooLarge => io::ErrorKind::InvalidInput,
            MachError::RcvInterrupted => io::ErrorKind::Interrupted,
            MachError::RcvPortChanged => io::ErrorKind::Other,
            MachError::RcvInvalidNotify => io::ErrorKind::InvalidInput,
            MachError::RcvInvalidData => io::ErrorKind::InvalidInput,
            MachError::RcvPortDied => io::ErrorKind::BrokenPipe,
            MachError::RcvInSet => io::ErrorKind::Other,
            MachError::RcvHeaderError => io::ErrorKind::Other,
            MachError::RcvBodyError => io::ErrorKind::Other,
            MachError::RcvInvalidType => io::ErrorKind::InvalidInput,
            MachError::RcvScatterSmall => io::ErrorKind::InvalidInput,
            MachError::RcvInvalidTrailer => io::ErrorKind::InvalidInput,
            MachError::RcvInProgressTimed => io::ErrorKind::Interrupted,
            MachError::RcvMalformedMessage => io::ErrorKind::InvalidData,
            MachError::NotifyNoSenders => io::ErrorKind::ConnectionReset,
            MachError::Unknown(_) => io::ErrorKind::Other,
        };
        io::Error::new(kind, mach_error)
    }
}

extern "C" {
    fn bootstrap_register2(
        bp: mach_port_t,
        service_name: name_t,
        sp: mach_port_t,
        flags: u64,
    ) -> kern_return_t;
    fn bootstrap_look_up(
        bp: mach_port_t,
        service_name: name_t,
        sp: *mut mach_port_t,
    ) -> kern_return_t;
    fn mach_msg_destroy(msg: *mut mach_msg_header_t);
}
