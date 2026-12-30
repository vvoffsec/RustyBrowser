//! Tests of the broker in our copy of `ipc-channel`: what a page process hands over on Windows is
//! checked before the browser process uses it.
//!
//! These have a file of their own, because the broker works for the whole process.
#![cfg(windows)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use ipc_channel::broker::{self, Connection};
use ipc_channel::ipc::{self, IpcOneShotServer, IpcReceiver, IpcSender, IpcSharedMemory};
use ipc_channel::router::ROUTER;
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetOverlappedResult, GetQueuedCompletionStatus, OVERLAPPED,
};
use windows_sys::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_MESSAGE, PIPE_TYPE_BYTE, PIPE_TYPE_MESSAGE,
};

/// Long enough for a slow and busy computer.
const LONG: Duration = Duration::from_secs(60);

const MESSAGES: u32 = PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE;

/// The connection of a page process, without the code that keeps an honest one to the rules.
struct Page(Connection);

impl Page {
    /// Also returns the browser's end of the channel.
    fn new<T: for<'de> Deserialize<'de> + Serialize>() -> (Self, IpcReceiver<T>) {
        static BROKER: OnceLock<String> = OnceLock::new();
        let broker = BROKER.get_or_init(|| broker::start().unwrap());
        let (server, token) = IpcOneShotServer::<u8>::new().unwrap();
        let page = Self(Connection::open(broker, &token).unwrap());
        page.0.introduce(std::process::id()).unwrap();
        page.send(&[0], &[]);
        let (receiver, _) = server.accept().unwrap();
        (page, receiver.to_opaque().to())
    }

    /// Hands something over, and returns the ticket for it, or 0.
    fn deposit(&self, handle: OwnedHandle) -> u128 {
        // The broker closes this handle.
        let raw = std::mem::ManuallyDrop::new(handle).as_raw_handle();
        self.deposit_number(raw as usize as u128)
    }

    fn deposit_number(&self, number: u128) -> u128 {
        const DEPOSIT: u8 = 2;
        // SAFETY: the connection keeps its handle open.
        let mut broker =
            unsafe { std::mem::ManuallyDrop::new(File::from_raw_handle(self.0.handles()[0])) };
        let mut request = vec![DEPOSIT];
        request.extend(number.to_le_bytes());
        broker.write_all(&request).unwrap();
        let mut ticket = [0; 16];
        broker.read_exact(&mut ticket).unwrap();
        u128::from_le_bytes(ticket)
    }

    fn send(&self, data: &[u8], attached: &[u8]) {
        write(self.0.handles()[1], &message(data, attached));
    }
}

fn message(data: &[u8], attached: &[u8]) -> Vec<u8> {
    let mut message = (data.len() as u32).to_ne_bytes().to_vec();
    message.extend((attached.len() as u32).to_ne_bytes());
    message.extend(data);
    message.extend(attached);
    message
}

/// What comes with a message: channels, and memory with its size. The last one has the data.
fn attached(channels: &[u128], memory: &[(u128, u64)], data: Option<(u128, u64)>) -> Vec<u8> {
    fn number(bytes: &mut Vec<u8>, mut number: u128) {
        while number > 0x7f {
            bytes.push(number as u8 | 0x80);
            number >>= 7;
        }
        bytes.push(number as u8);
    }
    let mut bytes = vec![0];
    number(&mut bytes, channels.len() as u128);
    for &channel in channels {
        number(&mut bytes, channel);
    }
    number(&mut bytes, memory.len() as u128);
    for &(ticket, size) in memory {
        number(&mut bytes, ticket);
        number(&mut bytes, size.into());
    }
    number(&mut bytes, data.is_some().into());
    if let Some((ticket, size)) = data {
        number(&mut bytes, ticket);
        number(&mut bytes, size.into());
    }
    bytes
}

fn owned(handle: HANDLE) -> OwnedHandle {
    assert!(!handle.is_null() && handle != INVALID_HANDLE_VALUE);
    // SAFETY: the callers have just created it, and don't keep it.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

/// The two ends of a pipe. The second one is for the sender.
fn pipe(kind: u32, size: u32, flags: u32) -> (OwnedHandle, OwnedHandle) {
    let name: Vec<u16> = format!(r"\\.\pipe\test-{}", uuid::Uuid::new_v4())
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: the name ends with a zero.
    unsafe {
        let mode = PIPE_ACCESS_DUPLEX | flags;
        let receiver = CreateNamedPipeW(name.as_ptr(), mode, kind, 1, size, size, 0, null());
        let receiver = owned(receiver);
        let access = GENERIC_READ | GENERIC_WRITE;
        let sender = CreateFileW(
            name.as_ptr(),
            access,
            0,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        );
        (receiver, owned(sender))
    }
}

fn memory(size: u32) -> OwnedHandle {
    // SAFETY: the call reads no memory.
    owned(unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            null(),
            PAGE_READWRITE,
            0,
            size,
            null(),
        )
    })
}

/// Waits until the write is done. Nothing else uses this end of the pipe meanwhile.
fn write(pipe: HANDLE, bytes: &[u8]) {
    let (mut state, mut size) = (OVERLAPPED::default(), 0);
    // SAFETY: everything stays in place until the write is done.
    unsafe {
        WriteFile(
            pipe,
            bytes.as_ptr(),
            bytes.len() as u32,
            null_mut(),
            &mut state,
        );
        assert!(GetOverlappedResult(pipe, &state, &mut size, 1) != 0);
    }
    assert_eq!(size as usize, bytes.len());
}

/// Like `write`.
fn read(pipe: HANDLE, bytes: &mut [u8]) -> usize {
    let (mut state, mut size) = (OVERLAPPED::default(), 0);
    // SAFETY: everything stays in place until the read is done.
    unsafe {
        let length = bytes.len() as u32;
        ReadFile(pipe, bytes.as_mut_ptr(), length, null_mut(), &mut state);
        assert!(GetOverlappedResult(pipe, &state, &mut size, 1) != 0);
    }
    size as usize
}

/// Two processes that read from the same pipe would get in each other's way.
#[test]
fn a_receiver_belongs_to_one_process() {
    let (page, receivers) = Page::new::<IpcReceiver<u8>>();
    for is_kept in [true, false] {
        let (receiver, sender) = pipe(MESSAGES, 65536, FILE_FLAG_OVERLAPPED);
        let copy = is_kept.then(|| receiver.try_clone().unwrap());
        let ticket = page.deposit(receiver);
        page.send(&[0], &attached(&[ticket], &[], None));
        match receivers.recv() {
            Ok(receiver) => {
                assert!(!is_kept);
                write(sender.as_raw_handle(), &message(&[5], &[]));
                assert_eq!(receiver.recv().unwrap(), 5);
            }
            Err(_) => assert!(is_kept),
        }
        drop(copy);
    }
}

/// Such a report contains an address.
#[test]
fn reads_are_not_reported_to_others() {
    let (page, receivers) = Page::new::<IpcReceiver<u8>>();
    let give = || {
        let (receiver, sender) = pipe(MESSAGES, 65536, FILE_FLAG_OVERLAPPED);
        // SAFETY: the pipe is open, and the port gets no other owner.
        let port = unsafe { CreateIoCompletionPort(receiver.as_raw_handle(), null_mut(), 0, 0) };
        let port = owned(port);
        let ticket = page.deposit(receiver);
        page.send(&[0], &attached(&[ticket], &[], None));
        (receivers.recv().unwrap(), sender, port)
    };
    let has_report = |port: &OwnedHandle| {
        let (mut size, mut key, mut state) = (0, 0, null_mut());
        // SAFETY: the pointers are to local variables.
        unsafe {
            GetQueuedCompletionStatus(port.as_raw_handle(), &mut size, &mut key, &mut state, 500);
        }
        !state.is_null()
    };

    let (receiver, sender, port) = give();
    write(sender.as_raw_handle(), &message(&[5], &[]));
    assert_eq!(receiver.recv().unwrap(), 5);
    assert!(!has_report(&port));

    // The router needs a port of its own, so it can't take such a pipe. Others don't notice.
    let (receiver, sender, port) = give();
    ROUTER.add_typed_route(receiver, Box::new(|_| ()));
    let (other_sender, other_receiver) = ipc::channel::<u8>().unwrap();
    let numbers = ROUTER.route_ipc_receiver_to_new_crossbeam_receiver(other_receiver);
    other_sender.send(7).unwrap();
    assert_eq!(numbers.recv_timeout(LONG), Ok(7));
    assert!(!has_report(&port));
    drop(sender);
}

#[test]
fn only_pipes_with_messages_are_passed_on() {
    let (page, _receiver) = Page::new::<u8>();
    let (receiver, sender) = pipe(MESSAGES, 65536, FILE_FLAG_OVERLAPPED);
    assert_ne!(page.deposit(receiver), 0);
    assert_ne!(page.deposit(sender), 0);
    for (kind, flags) in [(PIPE_TYPE_BYTE, FILE_FLAG_OVERLAPPED), (MESSAGES, 0)] {
        let (receiver, sender) = pipe(kind, 65536, flags);
        assert_eq!(page.deposit(receiver), 0);
        assert_eq!(page.deposit(sender), 0);
    }
    let program = File::open(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(page.deposit(program.into()), 0);
}

/// Some numbers always stand for something, such as the process or the thread that uses them.
#[test]
fn special_handles_are_refused() {
    let (page, receiver) = Page::new::<u8>();
    // In between are the input and the output of the process, which is also that of the tests here.
    for number in (0..=9).chain(13..=16) {
        let number = (-number as isize) as usize;
        assert_eq!(page.deposit_number(number as u128), 0, "{number:#x}");
        // Only the lower half of what the page sends is a handle.
        assert_eq!(page.deposit_number(number as u128 | 1 << 64), 0);
    }
    assert_eq!(page.deposit_number(u128::MAX), 0);
    // The page and the broker go on.
    let (channel, _sender) = pipe(MESSAGES, 65536, FILE_FLAG_OVERLAPPED);
    assert_ne!(page.deposit(channel), 0);
    page.send(&[5], &[]);
    assert_eq!(receiver.recv().unwrap(), 5);
}

#[test]
fn memory_cant_be_smaller_than_it_says() {
    const SIZE: u64 = 65536;
    let (page, receiver) = Page::new::<IpcSharedMemory>();
    for size in [SIZE, SIZE + 1, 2 * SIZE, 1 << 62, u64::MAX] {
        let ticket = page.deposit(memory(SIZE as u32));
        page.send(&[0], &attached(&[], &[(ticket, size)], None));
        page.send(
            &[],
            &attached(&[], &[], Some((page.deposit(memory(1)), size))),
        );
        // The browser skips the wrong ones.
        page.send(&[0], &attached(&[], &[(page.deposit(memory(1)), 1)], None));
        if size == SIZE {
            assert_eq!(receiver.recv().unwrap().len() as u64, SIZE);
        }
        assert_eq!(receiver.recv().unwrap().len(), 1);
    }
}

#[test]
fn malformed_messages_are_skipped() {
    let (page, receiver) = Page::new::<u8>();
    let (number_sender, numbers) = mpsc::channel();
    ROUTER.add_typed_route(
        receiver,
        Box::new(move |number| {
            if let Ok(number) = number {
                number_sender.send(number).unwrap();
            }
        }),
    );
    let channel = page.0.handles()[1];
    for length in [1, 7, 9, 5_000, 80_000] {
        for byte in [0, 1, 0x7f, 0xff] {
            write(channel, &vec![byte; length]);
        }
    }
    page.send(&[0], &[0xff; 3]);
    // There is no such ticket.
    page.send(&[0], &attached(&[5], &[], None));
    page.send(&[0], &attached(&[], &[(5, 1)], None));
    page.send(&[0], &attached(&[], &[], Some((5, 1))));
    page.send(&[9], &[]);
    assert_eq!(numbers.recv_timeout(LONG), Ok(9));
}

/// Another process can use the pipe at the same time.
#[test]
fn a_write_ends_only_when_it_is_done() {
    let (page, senders) = Page::new::<IpcSender<Vec<u8>>>();
    let (receiver, sender) = pipe(MESSAGES, 0, FILE_FLAG_OVERLAPPED);
    let copy = sender.try_clone().unwrap();
    let ticket = page.deposit(sender);
    page.send(&[0], &attached(&[ticket], &[], None));
    let sender = senders.recv().unwrap();
    let sending = thread::spawn(move || sender.send(vec![7; 20_000]).is_ok());

    thread::sleep(Duration::from_millis(500));
    let answering = thread::spawn(move || {
        let mut byte = [0];
        assert_eq!(read(copy.as_raw_handle(), &mut byte), 1);
        copy
    });
    write(receiver.as_raw_handle(), &[1]);
    let _copy = answering.join().unwrap();
    thread::sleep(Duration::from_millis(500));
    assert!(!sending.is_finished());

    let mut bytes = vec![0; 65536];
    let size = read(receiver.as_raw_handle(), &mut bytes);
    assert!(size > 20_000 && bytes[size - 20_000..size].iter().all(|&byte| byte == 7));
    assert!(sending.join().unwrap());
}
