//! Tests of our changed copy of `ipc-channel`: whatever a page process sends, and also if it
//! stops reading, the browser process must not end, wait for it or fill up.
//!
//! The code for each system is different, so nearly all of the tests run on every system.

use std::process::{Child, Command};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ipc_channel::TryRecvError;
use ipc_channel::ipc::{
    self, IpcBytesReceiver, IpcBytesSender, IpcMessage, IpcOneShotServer, IpcReceiver, IpcSender,
    IpcSharedMemory,
};
use ipc_channel::router::ROUTER;
use serde::{Deserialize, Serialize};

/// Long enough for a slow and busy computer.
const LONG: Duration = Duration::from_secs(60);

fn decode<T: for<'de> Deserialize<'de> + Serialize>(bytes: &[u8]) -> Option<T> {
    IpcMessage::from_data(bytes.to_vec()).to().ok()
}

/// A channel whose sender can send any bytes.
fn raw_channel<T: for<'de> Deserialize<'de> + Serialize>() -> (IpcBytesSender, IpcReceiver<T>) {
    let (raw_sender, raw_receiver) = ipc::bytes_channel().unwrap();
    let (sender, receiver) = ipc::channel::<IpcBytesReceiver>().unwrap();
    sender.send(raw_receiver).unwrap();
    // In a message, all receivers look the same.
    let receiver: IpcReceiver<IpcReceiver<T>> = receiver.to_opaque().to();
    (raw_sender, receiver.recv().unwrap())
}

/// Fails if the router doesn't pass on messages.
fn assert_router_works() {
    let (sender, receiver) = ipc::channel::<u32>().unwrap();
    let receiver = ROUTER.route_ipc_receiver_to_new_crossbeam_receiver(receiver);
    sender.send(7).unwrap();
    assert_eq!(receiver.recv_timeout(LONG), Ok(7));
}

/// A process has only so many mappings and files, and a page can send the browser a lot of memory.
#[test]
#[cfg(not(target_os = "macos"))]
fn copies_of_shared_memory_share_one_mapping() {
    let (sender, receiver) = ipc::channel().unwrap();
    sender
        .send(IpcSharedMemory::from_bytes(&[3; 5000]))
        .unwrap();
    let memory = receiver.recv().unwrap();
    let copies = [&memory; 100].map(IpcSharedMemory::clone);
    for copy in copies {
        assert_eq!(copy.as_ptr(), memory.as_ptr());
        // The receiver gets the memory, and the copy here stays.
        sender.send(copy.clone()).unwrap();
        assert_eq!(receiver.recv().unwrap(), memory);
        assert_eq!(copy[..], [3; 5000]);
    }
}

/// Fails if it takes too long, instead of waiting forever.
fn soon<T: Send + 'static>(task: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || sender.send(task()));
    receiver.recv_timeout(LONG).expect("this took too long")
}

/// Like the keys of IndexedDB, which have the most levels of all that pages send.
#[derive(Debug, Deserialize, PartialEq, Serialize)]
enum Key {
    Number(u8),
    Array(Vec<Key>),
}

fn nested_key(levels: usize) -> Vec<u8> {
    let mut bytes = [1, 1].repeat(levels);
    bytes.extend([0, 5]);
    bytes
}

#[test]
fn values_with_too_many_levels_are_refused() {
    let key = Key::Array(vec![Key::Array(vec![Key::Number(5)])]);
    assert_eq!(decode(&nested_key(2)), Some(key));
    assert!(decode::<Key>(&nested_key(100)).is_some());
    assert!(decode::<Key>(&nested_key(1_000)).is_none());

    let (sender, receiver) = raw_channel::<Key>();
    let (result_sender, result) = mpsc::channel();
    ROUTER.add_typed_route(
        receiver,
        Box::new(move |key| result_sender.send(key.is_ok()).unwrap()),
    );
    sender.send(&nested_key(1_000_000)).unwrap();
    assert_eq!(result.recv_timeout(LONG), Ok(false));
    sender.send(&nested_key(3)).unwrap();
    assert_eq!(result.recv_timeout(LONG), Ok(true));
}

#[test]
fn lengths_must_fit_the_message() {
    // The largest number there is.
    let mut length = vec![0xff; 9];
    length.push(1);
    assert!(decode::<Vec<u8>>(&length).is_none());
    assert!(decode::<String>(&length).is_none());
    // These parts take no bytes, so the end of the message doesn't stop them.
    assert!(soon({
        let length = length.clone();
        move || decode::<Vec<()>>(&length).is_none()
    }));
    assert!(soon(move || {
        decode::<std::collections::BTreeMap<(), ()>>(&length).is_none()
    }));
}

#[test]
fn small_messages_cant_take_much_memory() {
    type Large = Option<[u64; 32]>;
    let empty = |count: usize| {
        let mut bytes = Vec::new();
        let mut rest = count;
        while rest > 0x7f {
            bytes.push(rest as u8 | 0x80);
            rest >>= 7;
        }
        bytes.push(rest as u8);
        bytes.resize(bytes.len() + count, 0);
        bytes
    };
    assert_eq!(
        decode::<Vec<Large>>(&empty(1_000)).map(|list| list.len()),
        Some(1_000)
    );
    assert!(decode::<Vec<Large>>(&empty(20_000_000)).is_none());
}

#[test]
fn channels_that_arent_there_are_refused() {
    assert!(decode::<IpcSender<()>>(&[3]).is_none());
    assert!(decode::<IpcReceiver<()>>(&[0]).is_none());
    assert!(decode::<IpcSharedMemory>(&[0]).is_none());

    // The same one twice.
    let (sender, receiver) = ipc::channel::<(IpcSender<()>, u8)>().unwrap();
    let receiver: IpcReceiver<(IpcSender<()>, IpcSender<()>)> = receiver.to_opaque().to();
    sender.send((ipc::channel().unwrap().0, 0)).unwrap();
    assert!(receiver.recv().is_err());

    // One that nothing asks for is closed.
    let (sender, receiver) = ipc::channel::<IpcSender<()>>().unwrap();
    let receiver: IpcReceiver<u8> = receiver.to_opaque().to();
    let (inner_sender, inner_receiver) = ipc::channel::<()>().unwrap();
    sender.send(inner_sender).unwrap();
    assert_eq!(receiver.recv().unwrap(), 0);
    assert!(soon(move || inner_receiver.recv().is_err()));
}

/// macOS can tell the two apart. Elsewhere, the wrong end just doesn't work.
#[test]
fn a_channel_with_the_wrong_end_harms_nobody() {
    let (sender, receiver) = ipc::channel::<IpcSender<u8>>().unwrap();
    let receiver: IpcReceiver<IpcReceiver<u8>> = receiver.to_opaque().to();
    let (inner_sender, _inner_receiver) = ipc::channel().unwrap();
    sender.send(inner_sender).unwrap();
    let result = receiver.recv();
    assert!(result.is_err() || cfg!(not(target_os = "macos")));
    if let Ok(receiver) = result {
        ROUTER.add_typed_route(receiver, Box::new(|_| ()));
    }

    let (sender, receiver) = ipc::channel::<IpcReceiver<u8>>().unwrap();
    let receiver: IpcReceiver<IpcSender<u8>> = receiver.to_opaque().to();
    let (_inner_sender, inner_receiver) = ipc::channel().unwrap();
    sender.send(inner_receiver).unwrap();
    let result = receiver.recv();
    assert!(result.is_err() || cfg!(not(target_os = "macos")));
    drop(result);
    assert_router_works();
}

#[test]
fn a_panic_ends_only_its_own_route() {
    let (sender, receiver) = raw_channel::<String>();
    let (text_sender, texts) = mpsc::channel();
    ROUTER.add_typed_route(
        receiver,
        // Servo does this in many places.
        Box::new(move |text| text_sender.send(text.unwrap()).unwrap()),
    );
    sender.send(&[2, b'h', b'i']).unwrap();
    assert_eq!(texts.recv_timeout(LONG).as_deref(), Ok("hi"));
    sender.send(&[200]).unwrap();
    // The handler is gone, and with it what it holds.
    assert_eq!(
        texts.recv_timeout(LONG),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    let _ = sender.send(&[2, b'h', b'i']);
    assert_router_works();

    let (sender, receiver) = raw_channel::<String>();
    ROUTER.add_typed_one_shot_route(receiver, Box::new(|text| drop(text.unwrap())));
    sender.send(&[200]).unwrap();
    assert_router_works();
}

/// A large message takes a while, however fast its handler is.
#[cfg(not(windows))]
#[test]
fn a_large_message_doesnt_hold_up_others() {
    let (sender, receiver) = ipc::channel::<String>().unwrap();
    let (length_sender, lengths) = mpsc::channel();
    let (go_on, wait) = mpsc::channel::<()>();
    ROUTER.add_typed_route(
        receiver,
        Box::new(move |text| {
            let length = text.unwrap().len();
            length_sender.send(length).unwrap();
            if length > 1_000_000 {
                wait.recv().unwrap();
            }
        }),
    );
    const LENGTHS: [usize; 6] = [1, 2_000_000, 3, 4_000_000, 500_000, 6];
    for length in LENGTHS {
        sender.send("a".repeat(length)).unwrap();
    }
    for length in LENGTHS {
        assert_eq!(lengths.recv_timeout(LONG), Ok(length));
        assert_router_works();
        if length > 1_000_000 {
            go_on.send(()).unwrap();
        }
    }
    drop(sender);
    assert_eq!(
        lengths.recv_timeout(LONG),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[derive(Deserialize, Serialize)]
enum Load {
    Text(String),
    Memory(IpcSharedMemory),
    /// The number of this message has to be sent back.
    Channel(IpcSender<usize>),
}

fn letter(number: usize) -> u8 {
    b'a' + (number % 26) as u8
}

fn text(number: usize, length: usize) -> Load {
    Load::Text(char::from(letter(number)).to_string().repeat(length))
}

#[derive(Deserialize, Serialize)]
struct Page {
    process_id: u32,
    /// Each message has a number, to see that all arrive in order.
    messages: IpcSender<(usize, Load)>,
    /// Tells the process to start reading. It ends when the other channel closes.
    start: IpcSender<()>,
}

const PAGE_TOKEN: &str = "RUSTYBROWSER_TEST_CHANNEL";

/// Not a test, but what the process from `start_page` does.
#[test]
fn page_process() {
    let Ok(token) = std::env::var(PAGE_TOKEN) else {
        return;
    };
    let (messages, message_receiver) = ipc::channel().unwrap();
    let (start, start_receiver) = ipc::channel().unwrap();
    // On Windows, only one process can be connected at a time.
    let started = Instant::now();
    let browser = loop {
        match IpcSender::connect(token.clone()) {
            Ok(browser) => break browser,
            Err(error) => assert!(started.elapsed() < LONG, "{error}"),
        }
        thread::sleep(Duration::from_millis(10));
    };
    let page = Page {
        process_id: std::process::id(),
        messages,
        start,
    };
    // This fails if the browser turns this process away.
    if browser.send(page).is_err() {
        return;
    }

    let start: Result<(), _> = start_receiver.recv();
    let mut next = 0;
    while start.is_ok() {
        let Ok((number, load)) = message_receiver.recv() else {
            break;
        };
        assert_eq!(number, next);
        next += 1;
        match load {
            Load::Text(text) => assert!(text.bytes().all(|byte| byte == letter(number))),
            Load::Memory(memory) => assert!(memory.iter().all(|&byte| byte == letter(number))),
            Load::Channel(sender) => sender.send(number).unwrap(),
        }
    }
}

/// Starts another process, because channels within a process may be waited for.
fn start_page() -> (Child, Page) {
    let (server, token) = IpcOneShotServer::new().unwrap();
    let process = page_command(&token).spawn().unwrap();
    let (_, page) = soon(move || server.accept().unwrap());
    (process, page)
}

fn page_command(token: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["page_process", "--exact", "--nocapture"])
        .env(PAGE_TOKEN, token);
    command
}

/// Other programs can see the name of a channel, and be faster than the process it's for.
#[test]
fn only_the_right_process_is_accepted() {
    let (server, token) = IpcOneShotServer::<Page>::new().unwrap();
    let mut others: Vec<Child> = (0..3)
        .map(|_| page_command(&token).spawn().unwrap())
        .collect();
    thread::sleep(Duration::from_secs(1));
    let mut process = page_command(&token).spawn().unwrap();
    let id = process.id();
    let (_, page) = soon(move || server.accept_from(id, || true).unwrap());
    assert_eq!(page.process_id, id);
    page.messages.send((0, text(0, 1))).unwrap();
    page.start.send(()).unwrap();
    drop(page);
    assert!(soon(move || process.wait().unwrap()).success());

    for other in &mut others {
        let _ = other.kill();
        other.wait().unwrap();
    }
}

#[test]
fn a_busy_process_gets_all_messages_later() {
    ipc::never_wait_for_other_processes();
    let (mut process, page) = start_page();
    let Page {
        messages, start, ..
    } = page;

    const COUNT: usize = 5_000;
    let (number_sender, numbers) = ipc::channel().unwrap();
    soon(move || {
        for number in 0..COUNT {
            // Clones have to keep the order too.
            let sender = messages.clone();
            let load = match number % 100 {
                0 => text(number, 1_000_000),
                1 => Load::Memory(IpcSharedMemory::from_byte(letter(number), 100_000)),
                2 => Load::Channel(number_sender.clone()),
                _ => text(number, 1_000),
            };
            sender.send((number, load)).unwrap();
        }
    });

    start.send(()).unwrap();
    for number in (0..COUNT).filter(|number| number % 100 == 2) {
        assert_eq!(numbers.try_recv_timeout(LONG).unwrap(), number);
    }
    assert!(soon(move || process.wait().unwrap()).success());
}

/// Another process can send the browser a sender for one of the browser's own channels.
#[test]
fn a_sender_that_came_in_a_message_never_waits() {
    ipc::never_wait_for_other_processes();
    let (sender, receiver) = ipc::channel::<Vec<u32>>().unwrap();
    let (outer, inner) = ipc::channel().unwrap();
    outer.send(sender).unwrap();
    let received = inner.recv().unwrap();
    let received = soon(move || {
        // More than the 1,024 messages that a channel on macOS has space for.
        for number in 0..2000u32 {
            received.send(vec![number; 250]).unwrap();
        }
        received
    });
    for number in 0..2000 {
        assert_eq!(receiver.recv().unwrap(), [number; 250]);
    }
    drop(received);
}

#[test]
fn a_process_that_still_has_to_start_does_not_keep_senders_waiting() {
    ipc::never_wait_for_other_processes();
    let (sender, receiver) = ipc::for_another_process(ipc::channel).unwrap();
    const COUNT: usize = 100;
    soon(move || {
        for number in 0..COUNT {
            sender.send((number, vec![0u8; 100_000])).unwrap();
        }
    });
    // The process gets the receiver once it has started.
    let (first, content) = ipc::channel().unwrap();
    first.send(receiver).unwrap();
    let receiver = content.recv().unwrap();
    for expected in 0..COUNT {
        let (number, data): (usize, Vec<u8>) = receiver.try_recv_timeout(LONG).unwrap();
        assert_eq!((number, data.len()), (expected, 100_000));
    }
}

#[test]
fn a_sender_sees_what_still_waits() {
    ipc::never_wait_for_other_processes();
    let (mut process, page) = start_page();
    let Page {
        messages, start, ..
    } = page;
    let mut waiting = ipc::waiting_after_last_send();
    let mut number = 0;
    // The system has some space of its own.
    while waiting.bytes() == 0 {
        messages.send((number, text(number, 100_000))).unwrap();
        waiting = ipc::waiting_after_last_send();
        number += 1;
    }
    // One large message doesn't take away the space of the ones after it.
    for size in [150_000_000, 1_000_000, 1_000_000] {
        messages.send((number, text(number, size))).unwrap();
        number += 1;
    }
    assert!(waiting.bytes() > 150_000_000);

    let (other, _receiver) = ipc::channel().unwrap();
    other.send(0).unwrap();
    assert_eq!(ipc::waiting_after_last_send().bytes(), 0);

    start.send(()).unwrap();
    drop(messages);
    assert!(soon(move || process.wait().unwrap()).success());
    soon(move || {
        while waiting.bytes() > 0 {
            thread::sleep(Duration::from_millis(10));
        }
    });
}

#[test]
fn a_process_that_never_reads_is_cut_off() {
    ipc::never_wait_for_other_processes();
    let (mut process, page) = start_page();
    let sender = page.messages.clone();
    let sent = soon(move || {
        (0..2_000)
            .take_while(|&number| {
                let load = match number % 2 {
                    0 => text(number, 1_000_000),
                    _ => Load::Memory(IpcSharedMemory::from_byte(letter(number), 1_000_000)),
                };
                sender.send((number, load)).is_ok()
            })
            .count()
    });
    // On macOS, the system itself takes up to 1,024 messages of any size.
    let most = if cfg!(target_os = "macos") {
        1_300
    } else {
        200
    };
    assert!((30..most).contains(&sent), "{sent} messages were sent");
    assert!(page.messages.send((0, text(0, 1))).is_err());

    // Others don't notice.
    let (mut other_process, other_page) = start_page();
    let load = text(0, 1_000_000);
    other_page.messages.send((0, load)).unwrap();
    other_page.start.send(()).unwrap();
    drop(other_page);
    assert!(soon(move || other_process.wait().unwrap()).success());

    process.kill().unwrap();
    process.wait().unwrap();
}

/// Each channel stays below its own limit here.
#[test]
fn the_fullest_of_many_channels_is_cut_off() {
    // The other tests would count too, so this one gets a process of its own.
    const ALONE: &str = "RUSTYBROWSER_TEST_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["the_fullest_of_many_channels_is_cut_off", "--exact"])
            .env(ALONE, "1");
        assert!(soon(move || command.status().unwrap()).success());
        return;
    }
    ipc::never_wait_for_other_processes();
    // Clones count each time, but share their memory.
    let memory = IpcSharedMemory::from_byte(0, 32 << 20);
    let (mut processes, pages): (Vec<_>, Vec<_>) = (0..5).map(|_| start_page()).unzip();
    let send = |page: usize, load| pages[page].messages.send((0, load));
    let mut waiting = Vec::new();
    for page in 0..5 {
        // The system has some space of its own.
        while {
            send(page, text(0, 1)).unwrap();
            ipc::waiting_after_last_send().bytes() == 0
        } {}
        waiting.push(ipc::waiting_after_last_send());
    }

    // In total, 15 times 32 MB.
    for (page, count) in [4, 3, 3, 3, 2].into_iter().enumerate() {
        for _ in 0..count {
            send(page, Load::Memory(memory.clone())).unwrap();
        }
    }
    assert!(waiting.iter().all(|waiting| waiting.bytes() > 64 << 20));
    send(4, Load::Memory(memory.clone())).unwrap();
    assert_eq!(waiting[0].bytes(), 0);
    assert!(send(0, text(0, 1)).is_err());
    for page in 1..5 {
        send(page, text(0, 1)).unwrap();
    }

    for process in &mut processes {
        process.kill().unwrap();
        process.wait().unwrap();
    }
}

/// Within the browser process, sending has to wait, or a page that asks for a lot could cut off
/// the browser's own channels.
#[test]
fn nothing_is_lost_within_a_process() {
    ipc::never_wait_for_other_processes();
    const COUNT: usize = 1_000;
    let (sender, receiver) = ipc::channel::<(usize, Load)>().unwrap();
    let sending = thread::spawn(move || {
        for number in 0..COUNT {
            sender.send((number, text(number, 1_000_000))).unwrap();
        }
    });
    thread::sleep(Duration::from_secs(1));
    soon(move || {
        for number in 0..COUNT {
            assert_eq!(receiver.recv().unwrap().0, number);
        }
    });
    sending.join().unwrap();
}

/// On Windows, a message can arrive just when the time is up, before the read is cancelled.
#[test]
fn nothing_is_lost_when_the_time_is_up() {
    const COUNT: u32 = 10_000;
    let (sender, receiver) = ipc::channel().unwrap();
    let sending = thread::spawn(move || {
        for number in 0..COUNT {
            sender.send(number).unwrap();
            if number % 25 == 0 {
                // Unlike `sleep`, this ends with the same tick of the clock as the wait below. A
                // tick can take 16 ms.
                thread::park_timeout(Duration::from_millis(1));
            }
        }
    });
    soon(move || {
        for number in 0..COUNT {
            let received = loop {
                // Windows only waits for whole milliseconds, and a part of the first is over.
                match receiver.try_recv_timeout(Duration::from_millis(2)) {
                    Err(TryRecvError::Empty) => {}
                    result => break result.unwrap(),
                }
            };
            assert_eq!(received, number);
        }
    });
    sending.join().unwrap();
}

/// What no honest sender sends, straight to the socket.
#[cfg(target_os = "linux")]
mod raw_messages {
    use std::fs::File;
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

    use ipc_channel::ipc::IpcReceiverSet;

    use super::*;

    /// A channel and the socket of its sender.
    fn channel_with_socket<T>() -> (IpcSender<T>, IpcReceiver<T>, OwnedFd)
    where
        T: for<'de> Deserialize<'de> + Serialize,
    {
        let (server, name) = IpcOneShotServer::<Vec<u8>>::new().unwrap();
        let sender = IpcSender::<Vec<u8>>::connect(name.clone()).unwrap();
        sender.send(Vec::new()).unwrap();
        let (receiver, _) = server.accept().unwrap();
        let socket = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().to_str()?.parse().ok())
            .find(|&fd| is_connected_to(fd, &name))
            .unwrap();
        // SAFETY: the sender keeps the original open.
        let socket = unsafe { OwnedFd::from_raw_fd(libc::dup(socket)) };
        (sender.to_opaque().to(), receiver.to_opaque().to(), socket)
    }

    fn is_connected_to(fd: RawFd, name: &str) -> bool {
        // SAFETY: the pointers are to local variables, and the size is that of the address.
        unsafe {
            let mut address: libc::sockaddr_un = std::mem::zeroed();
            let mut size = size_of_val(&address) as u32;
            libc::getpeername(fd, (&raw mut address).cast(), &mut size) == 0
                && address.sun_family == libc::AF_UNIX as u16
                && std::ffi::CStr::from_ptr(address.sun_path.as_ptr()).to_str() == Ok(name)
        }
    }

    fn send(socket: &OwnedFd, bytes: &[u8], files: &[RawFd]) {
        // SAFETY: all pointers are to local variables that are large enough.
        unsafe {
            let mut part = libc::iovec {
                iov_base: bytes.as_ptr().cast_mut().cast(),
                iov_len: bytes.len(),
            };
            let mut control = [0u64; 64];
            let mut message: libc::msghdr = std::mem::zeroed();
            message.msg_iov = &mut part;
            message.msg_iovlen = 1;
            if !files.is_empty() {
                let size = size_of_val(files) as u32;
                message.msg_control = control.as_mut_ptr().cast();
                message.msg_controllen = libc::CMSG_SPACE(size) as _;
                let header = libc::CMSG_FIRSTHDR(&message);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(size) as _;
                let data = libc::CMSG_DATA(header).cast();
                std::ptr::copy_nonoverlapping(files.as_ptr(), data, files.len());
            }
            let sent = libc::sendmsg(socket.as_raw_fd(), &message, 0);
            assert_eq!(sent, bytes.len() as isize, "{}", io::Error::last_os_error());
        }
    }

    fn memory_file(flags: u32, size: i64) -> OwnedFd {
        // SAFETY: the name ends with a zero, and nothing else owns the new file.
        unsafe {
            let file = OwnedFd::from_raw_fd(libc::memfd_create(c"test".as_ptr(), flags));
            assert_eq!(libc::ftruncate(file.as_raw_fd(), size), 0);
            file
        }
    }

    #[test]
    fn malformed_messages_are_skipped() {
        let (sender, receiver, socket) = channel_with_socket::<u32>();
        let (number_sender, numbers) = mpsc::channel();
        ROUTER.add_typed_route(
            receiver,
            Box::new(move |number| {
                if let Ok(number) = number {
                    number_sender.send(number).unwrap();
                }
            }),
        );

        let (pipe, _writer) = io::pipe().unwrap();
        let program = File::open("/proc/self/exe").unwrap();
        let large = memory_file(0, 1 << 40);
        let empty = memory_file(libc::MFD_ALLOW_SEALING, 0);
        let mut ended = [0; 2];
        // SAFETY: there is space for both ends. Nothing else owns them.
        let ended = unsafe {
            let kind = libc::SOCK_STREAM;
            assert_eq!(
                libc::socketpair(libc::AF_UNIX, kind, 0, ended.as_mut_ptr()),
                0
            );
            ended.map(|end: RawFd| OwnedFd::from_raw_fd(end))
        };
        let files = [
            pipe.as_raw_fd(),
            program.as_raw_fd(),
            large.as_raw_fd(),
            empty.as_raw_fd(),
            ended[0].as_raw_fd(),
        ];

        let sizes = [0, 1, 1_000, 1 << 20, 1 << 40, usize::MAX];
        for first in sizes {
            for second in sizes {
                let numbers = [first.to_ne_bytes(), second.to_ne_bytes()].concat();
                for length in [0, 3, 8, 16] {
                    send(&socket, &numbers[..length], &[]);
                    for file in files {
                        if length > 0 {
                            send(&socket, &numbers[..length], &[file]);
                        }
                    }
                }
            }
            sender.send(5).unwrap();
            assert_eq!(numbers.recv_timeout(LONG), Ok(5), "after {first}");
        }
        assert_router_works();
    }

    #[test]
    fn a_flood_doesnt_hold_up_others() {
        let (_sender, receiver, socket) = channel_with_socket::<u32>();
        ROUTER.add_typed_route(receiver, Box::new(|_| ()));
        for _ in 0..4 {
            let socket = socket.try_clone().unwrap();
            let message = [&1usize.to_ne_bytes()[..], &[1]].concat();
            // SAFETY: the pointer and the length are those of the message.
            thread::spawn(move || unsafe {
                while libc::send(
                    socket.as_raw_fd(),
                    message.as_ptr().cast(),
                    message.len(),
                    0,
                ) > 0
                {}
            });
        }
        for _ in 0..100 {
            assert_router_works();
        }
        // SAFETY: the call only takes numbers. This ends the threads.
        unsafe { libc::shutdown(socket.as_raw_fd(), libc::SHUT_RDWR) };
    }

    /// Reading memory whose file has become shorter would end the browser.
    #[test]
    fn shared_memory_cant_shrink() {
        let (_sender, receiver, socket) = channel_with_socket::<IpcSharedMemory>();
        let message = [&1usize.to_ne_bytes()[..], &[0]].concat();

        let file = memory_file(libc::MFD_ALLOW_SEALING, 0);
        File::from(file.try_clone().unwrap())
            .write_all(&[3; 10_000])
            .unwrap();
        send(&socket, &message, &[file.as_raw_fd()]);
        let memory = receiver.recv().unwrap();
        // SAFETY: the call only takes numbers.
        assert_ne!(unsafe { libc::ftruncate(file.as_raw_fd(), 0) }, 0);
        assert!(memory.len() == 10_000 && memory.iter().all(|&byte| byte == 3));

        for flags in [0, libc::MFD_ALLOW_SEALING] {
            // Without the right to change this, or with nothing in it.
            let size = if flags == 0 { 10_000 } else { 0 };
            let file = memory_file(flags, size);
            send(&socket, &message, &[file.as_raw_fd()]);
            assert!(receiver.recv().is_err());
        }
    }

    /// A page can seal memory after the browser has mapped it, so that the next page can't.
    #[test]
    fn memory_that_cant_be_mapped_leaves_the_channel_open() {
        let (sender, receiver, socket) = channel_with_socket::<IpcSharedMemory>();
        let (memories, received) = mpsc::channel();
        ROUTER.add_typed_route(
            receiver,
            Box::new(move |memory| memories.send(memory).unwrap()),
        );
        let file = memory_file(libc::MFD_ALLOW_SEALING, 0);
        File::from(file.try_clone().unwrap())
            .write_all(&[3; 10_000])
            .unwrap();
        // SAFETY: the call only takes numbers.
        let sealed =
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_WRITE) };
        assert_eq!(sealed, 0);
        let message = [&1usize.to_ne_bytes()[..], &[0]].concat();
        send(&socket, &message, &[file.as_raw_fd()]);
        sender.send(IpcSharedMemory::from_byte(4, 9)).unwrap();
        let memory = received.recv_timeout(LONG).unwrap().unwrap();
        assert_eq!(*memory, [4; 9]);
    }

    /// A file can say that it is large without taking any space, but a copy of it does.
    #[test]
    fn shared_memory_cant_claim_more_than_there_is() {
        let (_sender, receiver, socket) = channel_with_socket::<IpcSharedMemory>();
        let message = [&1usize.to_ne_bytes()[..], &[0]].concat();
        for size in [100_000, 1 << 40] {
            let file = memory_file(libc::MFD_ALLOW_SEALING, size);
            send(&socket, &message, &[file.as_raw_fd()]);
            assert!(receiver.recv().is_err(), "{size}");
        }
    }

    /// Everything that is received at once is in memory at the same time.
    #[test]
    fn only_so_much_is_received_at_once() {
        const SIZE: usize = 10_000_000;
        const COUNT: usize = 20;
        let (_sender, receiver, socket) = channel_with_socket::<u8>();
        let (_sender, other_receiver, other_socket) = channel_with_socket::<u8>();
        let mut receivers = IpcReceiverSet::new().unwrap();
        receivers.add(receiver).unwrap();
        let other = receivers.add(other_receiver).unwrap();

        // The same file each time, so this costs the sender nothing.
        let file = memory_file(libc::MFD_ALLOW_SEALING, 0);
        File::from(file.try_clone().unwrap())
            .write_all(&vec![0; SIZE])
            .unwrap();
        let ends = [&socket; 60].map(|socket| socket.as_raw_fd());
        for _ in 0..COUNT {
            send(&socket, &SIZE.to_ne_bytes(), &[file.as_raw_fd()]);
            send(&socket, &[&1usize.to_ne_bytes()[..], &[0]].concat(), &ends);
        }
        send(
            &other_socket,
            &[&1usize.to_ne_bytes()[..], &[7]].concat(),
            &[],
        );

        let (mut received, mut turns, mut other_turn) = (0, 0, None);
        while received < 2 * COUNT + 1 {
            let results = receivers.select().unwrap();
            assert!(results.len() < 10, "{} at once", results.len());
            turns += 1;
            for result in results {
                received += 1;
                if result.unwrap().0 == other {
                    other_turn = Some(turns);
                }
            }
        }
        // The other channel didn't have to wait for all of that.
        assert!(other_turn.unwrap() <= 3, "{other_turn:?}");
    }

    /// The other end can change how the socket works, for everyone who has it.
    #[test]
    fn waiting_doesnt_depend_on_the_socket() {
        let (sender, receiver, socket) = channel_with_socket::<String>();
        let mut nonblocking = 1;
        // SAFETY: the pointer is to a local variable.
        unsafe { libc::ioctl(socket.as_raw_fd(), libc::FIONBIO, &mut nonblocking) };
        let sending = thread::spawn(move || {
            for _ in 0..100 {
                sender.send("a".repeat(100_000)).unwrap();
            }
        });
        thread::sleep(Duration::from_millis(200));
        for _ in 0..100 {
            assert_eq!(receiver.recv().unwrap().len(), 100_000);
        }
        sending.join().unwrap();
    }
}

/// What no honest sender sends, straight to the port.
#[cfg(target_os = "macos")]
mod raw_messages {
    use std::ffi::{CString, c_char};

    use super::*;

    #[repr(C)]
    struct Header {
        bits: u32,
        size: u32,
        remote_port: u32,
        local_port: u32,
        voucher_port: u32,
        id: i32,
    }

    unsafe extern "C" {
        static bootstrap_port: u32;
        fn bootstrap_look_up(bootstrap: u32, name: *const c_char, port: *mut u32) -> i32;
        fn mach_msg(
            message: *mut Header,
            option: i32,
            send_size: u32,
            receive_size: u32,
            receive_name: u32,
            timeout: u32,
            notify: u32,
        ) -> i32;
    }

    /// A channel and the port of its sender.
    fn channel_with_port<T>() -> (IpcSender<T>, IpcReceiver<T>, u32)
    where
        T: for<'de> Deserialize<'de> + Serialize,
    {
        let (server, name) = IpcOneShotServer::<Vec<u8>>::new().unwrap();
        let sender = IpcSender::<Vec<u8>>::connect(name.clone()).unwrap();
        let name = CString::new(name).unwrap();
        let mut port = 0;
        // SAFETY: the name ends with a zero, and `port` is a local variable.
        unsafe {
            assert_eq!(
                bootstrap_look_up(bootstrap_port, name.as_ptr(), &mut port),
                0
            )
        };
        sender.send(Vec::new()).unwrap();
        let (receiver, _) = server.accept().unwrap();
        (sender.to_opaque().to(), receiver.to_opaque().to(), port)
    }

    /// The content is what follows the header.
    fn send(port: u32, id: i32, content: &[u32]) {
        const COPY_SEND: u32 = 19;
        const SEND_MESSAGE: i32 = 1;
        let size = size_of::<Header>() + size_of_val(content);
        let header = Header {
            bits: COPY_SEND,
            size: size as u32,
            remote_port: port,
            local_port: 0,
            voucher_port: 0,
            id,
        };
        let mut message = vec![0u32; size / 4];
        message[size_of::<Header>() / 4..].copy_from_slice(content);
        let pointer = message.as_mut_ptr().cast::<Header>();
        // SAFETY: there is space for the header, and the size is that of the message.
        unsafe {
            pointer.write(header);
            assert_eq!(mach_msg(pointer, SEND_MESSAGE, size as u32, 0, 0, 0, 0), 0);
        }
    }

    #[test]
    fn malformed_messages_are_skipped() {
        let (sender, receiver, port) = channel_with_port::<u32>();
        let (number_sender, numbers) = mpsc::channel();
        ROUTER.add_typed_route(
            receiver,
            Box::new(move |number| {
                if let Ok(number) = number {
                    number_sender.send(number).unwrap();
                }
            }),
        );
        for value in [0, 1, 9, 0x101, 1 << 30, u32::MAX] {
            for length in [0, 1, 2, 4, 5, 100, 5_000] {
                send(port, 0, &vec![value; length]);
                // Without any ports or memory, up to where the data starts.
                let mut content = vec![value; length];
                content.insert(0, 0);
                send(port, 0, &content);
            }
            sender.send(5).unwrap();
            let received = std::iter::from_fn(|| numbers.recv_timeout(LONG).ok());
            assert!(received.into_iter().any(|number| number == 5));
        }
        assert_router_works();
    }

    /// The system says with such a message that all senders are gone.
    #[test]
    fn only_the_system_can_close_a_channel() {
        const NO_SENDERS: i32 = 70;
        let (sender, receiver, port) = channel_with_port::<u32>();
        let numbers = ROUTER.route_ipc_receiver_to_new_crossbeam_receiver(receiver);
        send(port, NO_SENDERS, &[0; 4]);
        sender.send(5).unwrap();
        assert_eq!(numbers.recv_timeout(LONG), Ok(5));
    }
}
