//! Windows. By default, every program of the same person may read and change this process. An
//! access list on the process, its threads and its token takes that away.

use std::ffi::c_void;
use std::io;
use std::mem::{offset_of, size_of, size_of_val};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{NonNull, null, null_mut};
use std::sync::{Mutex, PoisonError};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_SUCCESS, GetLastError,
    HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, SE_KERNEL_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, AdjustTokenPrivileges, CopySid,
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, GetLengthSid, GetTokenInformation,
    InitializeAcl, InitializeSecurityDescriptor, LookupPrivilegeValueW,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, SE_DEBUG_NAME, SE_PRIVILEGE_REMOVED,
    SE_TAKE_OWNERSHIP_NAME, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE,
    SetSecurityDescriptorDacl, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
    TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_QUERY_SOURCE, TOKEN_READ_CONTROL, TOKEN_USER,
    TOKEN_WRITE_DAC, TokenDefaultDacl, TokenUser, WELL_KNOWN_SID_TYPE, WinCreatorOwnerRightsSid,
    WinLocalSystemSid,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::ErrorReporting::{
    WER_FAULT_REPORTING_FLAG_NOHEAP, WerRegisterExcludedMemoryBlock, WerSetFlags,
    WerUnregisterExcludedMemoryBlock,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    VirtualLock,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetProcessWorkingSetSize, OpenProcessToken, OpenThread,
    PROCESS_ALL_ACCESS, PROCESS_MITIGATION_POLICY, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_READ_CONTROL, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, ProcessDynamicCodePolicy,
    ProcessExtensionPointDisablePolicy, ProcessImageLoadPolicy, ProcessSignaturePolicy,
    ProcessStrictHandleCheckPolicy, SetProcessMitigationPolicy, SetProcessWorkingSetSize,
    THREAD_ALL_ACCESS, THREAD_QUERY_LIMITED_INFORMATION, THREAD_READ_CONTROL, THREAD_SYNCHRONIZE,
    THREAD_WRITE_DAC,
};

use crate::{Error, Result};

pub fn page_size() -> usize {
    let mut info = SYSTEM_INFO::default();
    // SAFETY: the pointer is to a whole `SYSTEM_INFO`.
    unsafe { GetSystemInfo(&mut info) };
    info.dwPageSize as usize
}

/// Maps `length` zeroed bytes between two guard pages, and returns the start of the first guard.
///
/// `CryptProtectMemory` isn't used. It would keep a secret encrypted between uses, with a key in
/// the kernel. But these pages are locked and closed to other programs, whoever can read them
/// anyway is an administrator and can have them decrypted, and a hibernation file holds the
/// kernel's key too.
pub fn map(length: usize, page: usize) -> Option<NonNull<u8>> {
    // The guards are only reserved, never committed, so touching them fails.
    // SAFETY: asks for new addresses, away from all existing ones.
    let mapping = unsafe { VirtualAlloc(null(), length + 2 * page, MEM_RESERVE, PAGE_NOACCESS) };
    let mapping = NonNull::new(mapping)?;
    // SAFETY: the middle lies within what was just reserved, and nothing uses it yet.
    unsafe {
        let middle = mapping.as_ptr().byte_add(page);
        if VirtualAlloc(middle, length, MEM_COMMIT, PAGE_READWRITE).is_null() {
            VirtualFree(mapping.as_ptr(), 0, MEM_RELEASE);
            return None;
        }
        lock(middle, length);
        // Windows takes only 512 of these. The rest is covered by `protect_process`.
        if let Ok(length) = u32::try_from(length) {
            WerRegisterExcludedMemoryBlock(middle, length);
        }
    }
    Some(mapping.cast())
}

/// Keeps the pages out of the swap file. If Windows refuses even after asking for more, they stay
/// unlocked; see `SecretMemory`.
///
/// # Safety
/// `start` is the start of `length` committed bytes.
unsafe fn lock(start: *const c_void, length: usize) {
    /// Windows lets a program lock a little less than its minimum working set, which is 200 KB.
    static GROWING: Mutex<()> = Mutex::new(());
    const STEP: usize = 1 << 20;

    // SAFETY: the caller promises that these pages exist. Locking doesn't change them. The other
    // calls get pointers to local numbers and the handle for this process, which is always valid.
    unsafe {
        if VirtualLock(start, length) != 0 {
            return;
        }
        let _growing = GROWING.lock().unwrap_or_else(PoisonError::into_inner);
        // Another thread may have made room in the meantime.
        if VirtualLock(start, length) != 0 {
            return;
        }
        let (mut minimum, mut maximum) = (0, 0);
        if GetProcessWorkingSetSize(GetCurrentProcess(), &mut minimum, &mut maximum) != 0 {
            let more = length.saturating_add(STEP);
            SetProcessWorkingSetSize(
                GetCurrentProcess(),
                minimum.saturating_add(more),
                maximum.saturating_add(more),
            );
            if VirtualLock(start, length) != 0 {
                return;
            }
        }
    }
    super::MAY_BE_SWAPPED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// # Safety
/// `mapping` comes from `map` with the same `length` and `page`, and isn't used afterwards.
pub unsafe fn unmap(mapping: NonNull<u8>, _length: usize, page: usize) {
    // SAFETY: the caller promises that this is a whole mapping that nothing uses. Freeing it also
    // unlocks it.
    unsafe {
        WerUnregisterExcludedMemoryBlock(mapping.as_ptr().byte_add(page).cast());
        VirtualFree(mapping.as_ptr().cast(), 0, MEM_RELEASE);
    }
}

pub fn protect_process() -> Result<()> {
    drop_privileges()?;
    close_to_others()?;
    limit_code()?;
    limit_crash_reports()
}

/// Gives up the privileges to open what an access list forbids. An administrator can have them, and
/// a program that was started by one inherits them. The vault never needs them, and with them
/// `is_closed` would find every thread open.
fn drop_privileges() -> Result<()> {
    // SAFETY: only returns a number that stands for this process.
    let this = unsafe { GetCurrentProcess() };
    let token = open_token(this, TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES)?;
    for name in [SE_DEBUG_NAME, SE_TAKE_OWNERSHIP_NAME] {
        let mut removed = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            ..Default::default()
        };
        removed.Privileges[0].Attributes = SE_PRIVILEGE_REMOVED;
        // SAFETY: the name is a constant that ends with a zero, and `removed` is a whole struct for
        // one privilege. The null pointers mean that the old state isn't wanted.
        unsafe {
            check(LookupPrivilegeValueW(
                null(),
                name,
                &mut removed.Privileges[0].Luid,
            ))?;
            // Succeeds too if the token doesn't have it.
            check(AdjustTokenPrivileges(
                token.as_raw_handle(),
                0,
                &removed,
                0,
                null_mut(),
                null_mut(),
            ))?;
        }
    }
    Ok(())
}

/// What other programs of the person may still do with a thread. A handle to a thread is as good as
/// one to the process, as it can change what the thread runs next. They can't end or halt threads
/// either, so that nobody can stop just the one that locks the vault after a while.
const THREAD_RIGHTS: u32 = THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE;

/// Leaves other programs of the same person the right to see that the process exists, to wait for
/// its end and to end it.
///
/// An access list without an entry for "Owner Rights" isn't enough: the owner of a process may
/// always write a new list, unless such an entry says otherwise. KeePassXC does this too.
///
/// If `launch` has started this process, the first thread and all later ones are closed already.
fn close_to_others() -> Result<()> {
    // SAFETY: only returns a number that stands for this process.
    let this = unsafe { GetCurrentProcess() };
    let access = TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_READ_CONTROL | TOKEN_WRITE_DAC;
    let token = open_token(this, access)?;
    let person = Sid::of_person(&token)?;

    let mut threads = AccessList::new(&person, THREAD_ALL_ACCESS, THREAD_RIGHTS)?;
    set_default(&token, &mut threads)?;
    // Windows starts a few threads of its own before `main`, so this isn't the only one.
    close_own_threads(&threads)?;

    // Otherwise another program could open the token and undo the default for later threads.
    // The rights that stay are used by Windows libraries within this process.
    let token_rights = TOKEN_QUERY
        | TOKEN_QUERY_SOURCE
        | TOKEN_DUPLICATE
        | TOKEN_IMPERSONATE
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_ADJUST_PRIVILEGES;
    AccessList::new(&person, TOKEN_ALL_ACCESS, token_rights)?.set_on(token.as_raw_handle())?;

    // Comes last, because the right to ask about the process is also what it takes to open its
    // token. `AccessAtStart` holds that right back until here.
    let process = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE;
    AccessList::new(&person, PROCESS_ALL_ACCESS, process)?.set_on(this)
}

/// An access list for a process or thread that is about to be made, so that it's closed from the
/// first moment. Whoever makes it gets a handle with all rights regardless.
pub struct AccessAtStart {
    /// Points into the list, whose numbers stay in place when this value moves.
    descriptor: SECURITY_DESCRIPTOR,
    _list: AccessList,
}

impl AccessAtStart {
    pub fn of_process() -> Result<Self> {
        // The process adds the right to ask about it once its token is closed too.
        Self::new(PROCESS_ALL_ACCESS, PROCESS_SYNCHRONIZE | PROCESS_TERMINATE)
    }

    pub fn of_first_thread() -> Result<Self> {
        Self::new(THREAD_ALL_ACCESS, THREAD_RIGHTS)
    }

    fn new(all: u32, others: u32) -> Result<Self> {
        // SAFETY: only returns a number that stands for this process.
        let token = open_token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?;
        let mut list = AccessList::new(&Sid::of_person(&token)?, all, others)?;
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let pointer = (&raw mut descriptor).cast();
        // SAFETY: `descriptor` is whole, and the list is valid and lives as long as the result.
        unsafe {
            check(InitializeSecurityDescriptor(
                pointer,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            check(SetSecurityDescriptorDacl(pointer, 1, list.as_mut_ptr(), 0))?;
        }
        Ok(Self {
            descriptor,
            _list: list,
        })
    }

    /// Valid only while this value exists and stays in place.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&raw const self.descriptor).cast_mut().cast(),
            bInheritHandle: 0,
        }
    }
}

/// Closes the threads that a new process will start by itself, some of them before its `main`.
/// Call this while the process is still suspended.
pub fn close_later_threads(process: &OwnedHandle) -> Result<()> {
    let access = TOKEN_QUERY | TOKEN_ADJUST_DEFAULT;
    let token = open_token(process.as_raw_handle(), access)?;
    let person = Sid::of_person(&token)?;
    let mut threads = AccessList::new(&person, THREAD_ALL_ACCESS, THREAD_RIGHTS)?;
    set_default(&token, &mut threads)
}

/// `process` must be open.
fn open_token(process: HANDLE, access: u32) -> Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: the callers pass an open handle, and `token` can take a handle.
    check(unsafe { OpenProcessToken(process, access, &mut token) })?;
    // SAFETY: Windows just gave us this handle, so nobody else owns it.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

/// Threads get their access list from the token of the process. Everything else made without its
/// own access list gets this one too, such as named events, and child processes until they
/// change it.
fn set_default(token: &OwnedHandle, list: &mut AccessList) -> Result<()> {
    let default = TOKEN_DEFAULT_DACL {
        DefaultDacl: list.as_mut_ptr(),
    };
    // SAFETY: the pointer and size describe a whole `TOKEN_DEFAULT_DACL`, whose list is valid.
    // Windows copies both.
    check(unsafe {
        SetTokenInformation(
            token.as_raw_handle(),
            TokenDefaultDacl,
            (&raw const default).cast(),
            size_of_val(&default) as u32,
        )
    })
}

fn close_own_threads(list: &AccessList) -> Result<()> {
    // SAFETY: takes no pointers.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: Windows just gave us this handle, so nobody else owns it.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    // SAFETY: only returns a number.
    let this = unsafe { GetCurrentProcessId() };

    // SAFETY: the snapshot is open, and `entry` is whole and says its size.
    let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        if entry.th32OwnerProcessID == this {
            match open_thread(entry.th32ThreadID, THREAD_READ_CONTROL | THREAD_WRITE_DAC) {
                Ok(thread) => list.set_on(thread.as_raw_handle())?,
                // The thread has ended since the snapshot.
                Err(ERROR_INVALID_PARAMETER) => {}
                // The thread began with the new default, so not even this process can change its
                // list any more.
                Err(ERROR_ACCESS_DENIED) if is_closed(entry.th32ThreadID) => {}
                Err(ERROR_ACCESS_DENIED) => {
                    return Err(Error::Refused("a thread of the vault is open to others"));
                }
                Err(error) => return Err(io::Error::from_raw_os_error(error as i32).into()),
            }
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    // SAFETY: only reads the error of the call above.
    if unsafe { GetLastError() } != ERROR_NO_MORE_FILES {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// The error is the number that Windows has for it.
fn open_thread(thread: u32, access: u32) -> std::result::Result<OwnedHandle, u32> {
    // SAFETY: neither call takes pointers, and the second only reads the error of the first.
    unsafe {
        let handle = OpenThread(access, 0, thread);
        if handle.is_null() {
            return Err(GetLastError());
        }
        // Windows just gave us this handle, so nobody else owns it.
        Ok(OwnedHandle::from_raw_handle(handle))
    }
}

/// Whether the person's programs get no other rights to a thread than they should. This process is
/// one of those programs, so trying is enough.
fn is_closed(thread: u32) -> bool {
    (0..u32::BITS)
        .map(|bit| 1 << bit)
        .filter(|right| THREAD_ALL_ACCESS & !(THREAD_RIGHTS | THREAD_READ_CONTROL) & right != 0)
        .all(|right| open_thread(thread, right).is_err())
}

/// The name that Windows uses for a person or group. The numbers keep it aligned.
struct Sid([u32; SECURITY_MAX_SID_SIZE as usize / 4]);

impl Sid {
    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> Result<Self> {
        let mut sid = Self([0; _]);
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: `sid` has room for `size` bytes, the most that any name takes.
        check(unsafe {
            CreateWellKnownSid(kind, null_mut(), sid.0.as_mut_ptr().cast(), &mut size)
        })?;
        Ok(sid)
    }

    fn of_person(token: &OwnedHandle) -> Result<Self> {
        // A `TOKEN_USER`, which points to the name that follows it.
        let mut user = [0_u64; (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize) / 8 + 1];
        let mut size = 0;
        // SAFETY: the token is open for questions, and the pointer and size describe `user`.
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                user.as_mut_ptr().cast(),
                size_of_val(&user) as u32,
                &mut size,
            )
        })?;
        let mut sid = Self([0; _]);
        // SAFETY: Windows filled in a `TOKEN_USER`, and `user` is aligned for it and hasn't moved,
        // so its pointer is valid. `sid` has room for any name.
        check(unsafe {
            let name = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            CopySid(SECURITY_MAX_SID_SIZE, sid.0.as_mut_ptr().cast(), name)
        })?;
        Ok(sid)
    }

    /// Such as `S-1-5-21-…`, in UTF-16.
    fn text(&self) -> Result<Vec<u16>> {
        let mut text = null_mut();
        // SAFETY: every `Sid` is filled in by Windows when it's made, and `text` can take a pointer.
        check(unsafe { ConvertSidToStringSidW(self.as_ptr(), &mut text) })?;
        // SAFETY: Windows made this text, which ends with a zero, and wants it freed like this. It
        // isn't used after that.
        unsafe {
            let length = (0..).take_while(|place| *text.add(*place) != 0).count();
            let own = std::slice::from_raw_parts(text, length).to_vec();
            LocalFree(text.cast());
            Ok(own)
        }
    }

    fn as_ptr(&self) -> PSID {
        self.0.as_ptr().cast_mut().cast()
    }

    fn size(&self) -> usize {
        // SAFETY: every `Sid` is filled in by Windows when it's made.
        unsafe { GetLengthSid(self.as_ptr()) as usize }
    }
}

/// The number that Windows has for the person, in UTF-16.
pub fn person() -> Result<Vec<u16>> {
    // SAFETY: only returns a number that stands for this process.
    let token = open_token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?;
    Sid::of_person(&token)?.text()
}

/// Who may do what. The numbers keep it aligned.
struct AccessList(Vec<u32>);

impl AccessList {
    /// The system keeps `all` rights: its services need some, and can take the rest anyway.
    fn new(person: &Sid, all: u32, others: u32) -> Result<Self> {
        let entries = [
            (Sid::well_known(WinLocalSystemSid)?, all),
            // In place of the owner's usual right to change this list.
            (
                Sid::well_known(WinCreatorOwnerRightsSid)?,
                PROCESS_READ_CONTROL,
            ),
        ];
        let entries = entries
            .iter()
            .map(|(sid, rights)| (sid, *rights))
            .chain([(person, others)]);

        // Each entry ends with a name, of which the struct counts only the first number.
        let size = size_of::<ACL>()
            + entries
                .clone()
                .map(|(sid, _)| offset_of!(ACCESS_ALLOWED_ACE, SidStart) + sid.size())
                .sum::<usize>();
        let mut list = Self(vec![0; size.div_ceil(4)]);
        let size = size_of_val(list.0.as_slice()) as u32;
        // SAFETY: the pointer and size describe the list's own memory, aligned to 4 bytes.
        check(unsafe { InitializeAcl(list.as_mut_ptr(), size, ACL_REVISION) })?;
        for (sid, rights) in entries {
            // SAFETY: the list was just made valid, knows its size, and `sid` is valid.
            check(unsafe {
                AddAccessAllowedAce(list.as_mut_ptr(), ACL_REVISION, rights, sid.as_ptr())
            })?;
        }
        Ok(list)
    }

    fn as_mut_ptr(&mut self) -> *mut ACL {
        self.0.as_mut_ptr().cast()
    }

    fn set_on(&self, object: HANDLE) -> Result<()> {
        // SAFETY: callers pass an open handle, and the list is valid.
        let result = unsafe {
            SetSecurityInfo(
                object,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                self.0.as_ptr().cast(),
                null(),
            )
        };
        if result == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(result as i32).into())
        }
    }
}

/// Keeps foreign code out, even if another program finds a way to plant some.
///
/// None of this touches the program itself or the libraries it started with, so it needs no
/// signature. It does rule out just-in-time compilers and most graphics drivers, which make code
/// while running or aren't signed by Microsoft: the vault's windows have to be drawn without the
/// graphics card, and the browser process needs a milder version of this.
fn limit_code() -> Result<()> {
    // The numbers are the bit fields of the structs PROCESS_MITIGATION_..._POLICY in winnt.h.

    // ProhibitDynamicCode: memory can't become code, and code can't be changed.
    set_policy(ProcessDynamicCodePolicy, 1)?;
    // MicrosoftSignedOnly: new libraries need a signature from Microsoft, as Windows Hello and the
    // provider for the security chip have. MitigationOptIn would also let in certified drivers for
    // smart cards, but on Windows Server 2022 it let in a library without any signature.
    set_policy(ProcessSignaturePolicy, 1)?;
    // NoRemoteImages, NoLowMandatoryLabelImages (files that a sandboxed program could have
    // written) and PreferSystem32Images (so that a planted file can't pose as a Windows library).
    set_policy(ProcessImageLoadPolicy, 1 | 1 << 1 | 1 << 2)?;
    // DisableExtensionPoints: old ways to have a library loaded into every program, such as hooks.
    set_policy(ProcessExtensionPointDisablePolicy, 1)?;
    // RaiseExceptionOnInvalidHandleReference and HandleExceptionsPermanentlyEnabled: ends the
    // program when it uses a handle that it closed before. Windows wants both or neither.
    set_policy(ProcessStrictHandleCheckPolicy, 1 | 1 << 1)
}

/// Each of these policies is a struct that holds one 32-bit number.
fn set_policy(policy: PROCESS_MITIGATION_POLICY, flags: u32) -> Result<()> {
    // SAFETY: the pointer and size describe `flags`, which has the layout of the policy's struct.
    check(unsafe {
        SetProcessMitigationPolicy(policy, (&raw const flags).cast(), size_of_val(&flags))
    })
}

/// Keeps memory out of crash reports. The error mode ends the program without a report after most
/// crashes. A Rust panic that aborts is reported regardless, without the heap but with the stacks,
/// so secrets shouldn't be on a stack for long. Full dumps need an administrator to turn them on.
fn limit_crash_reports() -> Result<()> {
    // SAFETY: neither call takes pointers.
    let result = unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        WerSetFlags(WER_FAULT_REPORTING_FLAG_NOHEAP)
    };
    if result < 0 {
        return Err(io::Error::from_raw_os_error(result).into());
    }
    Ok(())
}

fn check(result: windows_sys::core::BOOL) -> Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Memory::VirtualUnlock;

    use crate::harden::SecretMemory;

    #[test]
    fn stays_locked_beyond_the_usual_limit() {
        // 4 MB of pages, where 200 KB is the usual limit.
        let keys: Vec<_> = (0..1000).map(|_| SecretMemory::new(32)).collect();
        for key in &keys {
            // SAFETY: the page exists. This fails if it isn't locked.
            let unlocked = unsafe { VirtualUnlock(key.as_ptr().cast(), key.len()) };
            assert_ne!(unlocked, 0, "{}", std::io::Error::last_os_error());
        }
    }
}
