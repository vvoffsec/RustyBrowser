//! The Linux sandbox: a small environment, Landlock for files, and seccomp for system calls.
//!
//! Servo connects to the browser through a named Unix socket as the first thing it does in a
//! content process. Every other local service, such as D-Bus or the display server, is also
//! reached by connecting to a socket, so connecting has to be possible exactly once. To get that
//! without changing Servo, the kernel pauses the first `connect` call and hands it to a helper
//! thread. The helper applies the final system call filter to every thread, and only then lets
//! that one call finish.

use std::error::Error;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;

use landlock::{
    ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope, path_beneath_rules,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, apply_filter, apply_filter_all_threads,
};

use super::environment;

/// Environment variables a content process may see, besides those for the language.
const ALLOWED_ENVIRONMENT: &[&str] = &[
    "HOME",
    "LANGUAGE",
    "RUST_BACKTRACE",
    "RUST_LOG",
    super::MOTION,
    "TZ",
    "XDG_DATA_HOME",
];

/// What a content process may read. It may not write anywhere.
const READABLE_PATHS: &[&str] = &[
    // Fonts. The browser process picks a font, and the content process opens it.
    "/usr/share/fonts",
    "/usr/local/share/fonts",
    "/usr/share/texmf/fonts",
    "/run/current-system/sw/share/X11/fonts",
    // Time zones.
    "/etc/localtime",
    "/usr/share/zoneinfo",
    // The number and speed of processors, to decide how many threads to start.
    "/sys/devices/system/cpu",
    // Nothing else in `/proc`. Even a process's own folder there says a lot about the computer,
    // such as its network connections and disks. Servo needs none of it after this point.
    "/proc/sys/vm/overcommit_memory",
];

/// Called in the browser process at startup, before it starts any thread. Fails if the kernel
/// can't restrict file access.
pub fn check() -> Result<(), Box<dyn Error>> {
    environment::forget_marker();
    const GET_VERSION: libc::c_uint = 1;
    // SAFETY: with this flag, the call only returns a version number and takes no other input.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0,
            GET_VERSION,
        )
    };
    if version < 1 {
        return Err(
            "web pages can't be sandboxed: this needs Linux 5.13 or later with Landlock".into(),
        );
    }
    Ok(())
}

/// The first part of [`enter`], for a process that has something to do before the rest.
pub fn clean_environment() -> std::io::Result<()> {
    environment::clean(ALLOWED_ENVIRONMENT)
}

/// Called in a content process before anything else, while it still has only one thread.
///
/// The lock-down is complete once the process makes its first `connect` call. If any part of it
/// can't be applied, this returns an error or ends the process.
pub fn enter(_token: &str) -> Result<(), Box<dyn Error>> {
    clean_environment()?;
    limit_open_files()?;
    // If the memory is full, the system ends a page and not the browser. Without it, all still works.
    let _ = std::fs::write("/proc/self/oom_score_adj", "500");
    restrict_files()?;
    restrict_system_calls()
}

/// The browser itself can have many more. The process can't raise this again.
fn limit_open_files() -> std::io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls only use `limit`, which outlives them.
    let result = unsafe {
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
        limit.rlim_max = limit.rlim_max.min(8192);
        limit.rlim_cur = limit.rlim_cur.min(limit.rlim_max);
        libc::setrlimit(libc::RLIMIT_NOFILE, &limit)
    };
    match result {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

fn restrict_files() -> Result<(), Box<dyn Error>> {
    let mut readable: Vec<PathBuf> = READABLE_PATHS.iter().map(PathBuf::from).collect();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        readable.push(home.join(".fonts"));
        readable.push(home.join(".local/share/fonts"));
    }
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        readable.push(data.join("fonts"));
    }

    // Paths that don't exist are skipped.
    let rules = path_beneath_rules(&readable, AccessFs::ReadFile | AccessFs::ReadDir);
    let status = Ruleset::default()
        // File access must be restricted, which needs Linux 5.13.
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V1))?
        // Newer kernels can restrict more. Connecting to sockets by path (ABI 9) is left out,
        // because the system call filter already prevents that.
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(ABI::V8))?
        .handle_access(AccessNet::from_all(ABI::V4))?
        .scope(Scope::from_all(ABI::V6))?
        .create()?
        .add_rules(rules)?
        .restrict_self()?;
    if status.ruleset == RulesetStatus::NotEnforced || !status.no_new_privs {
        return Err("the kernel did not apply the file restrictions".into());
    }
    Ok(())
}

fn restrict_system_calls() -> Result<(), Box<dyn Error>> {
    // The C library falls back to `clone` when `clone3` doesn't exist. Only the arguments of
    // `clone` can be checked.
    apply_filter(&clone3_filter()?)?;

    let final_filter = final_filter()?;
    let listener = pause_connect_calls()?;
    std::thread::Builder::new()
        .name("SandboxSetup".into())
        .spawn(move || {
            if let Err(error) = finish_on_first_connect(&listener, &final_filter) {
                eprintln!("Could not sandbox the page process: {error}");
                std::process::exit(1);
            }
        })?;
    Ok(())
}

/// Makes the kernel pause every `connect` call until it's answered through the returned listener.
fn pause_connect_calls() -> io::Result<OwnedFd> {
    let statement = |code: u32, k: u32| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    };
    let mut program = [
        // The system call number is the first field of `seccomp_data`.
        statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: libc::SYS_connect as u32,
        },
        statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_USER_NOTIF),
        statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: `program` points to a valid filter for the duration of the call. On success the
    // kernel returns a new file descriptor that nothing else owns.
    unsafe {
        let listener = libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &program,
        );
        if listener < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(listener as i32))
    }
}

const fn seccomp_ioctl(number: u64, size: usize) -> u64 {
    const READ_AND_WRITE: u64 = 3;
    (READ_AND_WRITE << 30) | ((size as u64) << 16) | ((b'!' as u64) << 8) | number
}
const RECEIVE_PAUSED_CALL: u64 = seccomp_ioctl(0, size_of::<libc::seccomp_notif>());
const ANSWER_PAUSED_CALL: u64 = seccomp_ioctl(1, size_of::<libc::seccomp_notif_resp>());

/// Waits for the first `connect` call, applies the final filter to all threads, then lets that
/// one call continue. The final filter refuses every later one.
fn finish_on_first_connect(
    listener: &OwnedFd,
    final_filter: &BpfProgram,
) -> Result<(), Box<dyn Error>> {
    // SAFETY: both structures are plain data for which zero is valid, and each pointer refers to
    // the structure that its request expects.
    unsafe {
        let mut call: libc::seccomp_notif = zeroed();
        if libc::ioctl(listener.as_raw_fd(), RECEIVE_PAUSED_CALL as _, &mut call) < 0 {
            return Err(io::Error::last_os_error().into());
        }
        apply_filter_all_threads(final_filter)?;

        let mut answer: libc::seccomp_notif_resp = zeroed();
        answer.id = call.id;
        answer.flags = libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32;
        if libc::ioctl(listener.as_raw_fd(), ANSWER_PAUSED_CALL as _, &mut answer) < 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

fn clone3_filter() -> Result<BpfProgram, seccompiler::BackendError> {
    SeccompFilter::new(
        [(libc::SYS_clone3, vec![])].into(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()
}

/// Allows only the system calls below. All others fail with a permission error.
fn final_filter() -> Result<BpfProgram, seccompiler::BackendError> {
    let mut rules: Vec<(i64, Vec<SeccompRule>)> = ALLOWED_SYSTEM_CALLS
        .iter()
        .map(|&call| (call, vec![]))
        .collect();

    let own_process = u64::from(std::process::id());
    let not_for_writing =
        (libc::O_WRONLY | libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND) as u64;
    rules.extend([
        // Threads, but no new processes.
        (
            libc::SYS_clone,
            vec![SeccompRule::new(vec![masked(
                0,
                libc::CLONE_THREAD as u64,
                libc::CLONE_THREAD as u64,
            )?])?],
        ),
        (
            libc::SYS_openat,
            vec![SeccompRule::new(vec![masked(2, not_for_writing, 0)?])?],
        ),
        // Pairs of connected sockets, for talking to the browser process. Datagram sockets are
        // left out, because they can send to any address.
        (
            libc::SYS_socketpair,
            [libc::SOCK_SEQPACKET, libc::SOCK_STREAM]
                .into_iter()
                .map(|kind| {
                    const KIND_MASK: u64 = 0xf;
                    SeccompRule::new(vec![
                        equals(0, libc::AF_UNIX as u64)?,
                        masked(1, KIND_MASK, kind as u64)?,
                    ])
                })
                .collect::<Result<_, _>>()?,
        ),
        // Only for ending this process after a crash.
        (
            libc::SYS_tgkill,
            vec![SeccompRule::new(vec![
                equals(0, own_process)?,
                equals(2, libc::SIGABRT as u64)?,
            ])?],
        ),
        // Reading this process's limits, not changing them.
        (
            libc::SYS_prlimit64,
            vec![SeccompRule::new(vec![
                equals(0, 0)?,
                SeccompCondition::new(2, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)?,
            ])?],
        ),
        (
            libc::SYS_sched_setaffinity,
            vec![SeccompRule::new(vec![equals(0, 0)?])?],
        ),
        (
            libc::SYS_prctl,
            any_of(
                0,
                &[
                    libc::PR_SET_NAME as u64,
                    libc::PR_GET_NAME as u64,
                    libc::PR_SET_VMA as u64,
                ],
            )?,
        ),
        (
            libc::SYS_fcntl,
            any_of(
                1,
                &[
                    libc::F_GETFD as u64,
                    libc::F_SETFD as u64,
                    libc::F_GETFL as u64,
                    libc::F_SETFL as u64,
                    libc::F_DUPFD as u64,
                    libc::F_DUPFD_CLOEXEC as u64,
                    libc::F_ADD_SEALS as u64,
                    libc::F_GET_SEALS as u64,
                ],
            )?,
        ),
        // Talking over connections that already exist, without urgent data (`MSG_OOB`). Few programs
        // use that, so the kernel's code for it has had more mistakes.
        (libc::SYS_sendto, only_flags(3, SEND_FLAGS)?),
        (libc::SYS_sendmsg, only_flags(2, SEND_FLAGS)?),
        (libc::SYS_recvfrom, only_flags(3, RECEIVE_FLAGS)?),
        (libc::SYS_recvmsg, only_flags(2, RECEIVE_FLAGS)?),
        (
            libc::SYS_ioctl,
            any_of(
                1,
                &[
                    libc::TCGETS,
                    libc::FIOCLEX,
                    libc::FIONBIO,
                    libc::FIONREAD,
                    // Lets `finish_on_first_connect` finish.
                    ANSWER_PAUSED_CALL,
                ],
            )?,
        ),
    ]);
    #[cfg(target_arch = "x86_64")]
    rules.push((
        libc::SYS_open,
        vec![SeccompRule::new(vec![masked(1, not_for_writing, 0)?])?],
    ));

    SeccompFilter::new(
        rules.into_iter().collect(),
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()
}

type RuleResult<T> = Result<T, seccompiler::BackendError>;

/// Compares the low 32 bits, which is all the kernel looks at for these arguments.
fn equals(argument: u8, value: u64) -> RuleResult<SeccompCondition> {
    SeccompCondition::new(argument, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, value)
}

fn masked(argument: u8, mask: u64, value: u64) -> RuleResult<SeccompCondition> {
    SeccompCondition::new(
        argument,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::MaskedEq(mask),
        value,
    )
}

fn any_of(argument: u8, values: &[u64]) -> RuleResult<Vec<SeccompRule>> {
    values
        .iter()
        .map(|&value| SeccompRule::new(vec![equals(argument, value)?]))
        .collect()
}

/// Allows the call with any of these flags, but no others.
fn only_flags(argument: u8, flags: i32) -> RuleResult<Vec<SeccompRule>> {
    let others = u64::from(!flags as u32);
    Ok(vec![SeccompRule::new(vec![masked(argument, others, 0)?])?])
}

const SEND_FLAGS: i32 = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
const RECEIVE_FLAGS: i32 = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;

const ALLOWED_SYSTEM_CALLS: &[i64] = &[
    // Memory. Compiled JavaScript needs executable memory, so that stays possible.
    libc::SYS_brk,
    libc::SYS_madvise,
    libc::SYS_membarrier,
    libc::SYS_memfd_create,
    libc::SYS_ftruncate,
    libc::SYS_mmap,
    libc::SYS_mprotect,
    libc::SYS_mremap,
    libc::SYS_munmap,
    // Threads. `clone3` is refused by its own filter, with the error the C library expects.
    libc::SYS_clone3,
    libc::SYS_exit,
    libc::SYS_exit_group,
    libc::SYS_futex,
    libc::SYS_get_robust_list,
    libc::SYS_getcpu,
    libc::SYS_rseq,
    libc::SYS_sched_get_priority_max,
    libc::SYS_sched_get_priority_min,
    libc::SYS_sched_getaffinity,
    libc::SYS_sched_getparam,
    libc::SYS_sched_getscheduler,
    libc::SYS_sched_yield,
    libc::SYS_set_robust_list,
    libc::SYS_set_tid_address,
    // Signal handling.
    libc::SYS_restart_syscall,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigtimedwait,
    libc::SYS_sigaltstack,
    // Time.
    libc::SYS_clock_getres,
    libc::SYS_clock_gettime,
    libc::SYS_clock_nanosleep,
    libc::SYS_gettimeofday,
    libc::SYS_nanosleep,
    // Reading files that Landlock allows, and using files that are already open.
    libc::SYS_close,
    libc::SYS_dup,
    libc::SYS_dup3,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_fstat,
    libc::SYS_getdents64,
    libc::SYS_lseek,
    libc::SYS_newfstatat,
    libc::SYS_pread64,
    libc::SYS_preadv,
    libc::SYS_pwrite64,
    libc::SYS_read,
    libc::SYS_readlinkat,
    libc::SYS_readv,
    libc::SYS_statx,
    libc::SYS_write,
    libc::SYS_writev,
    // Waiting.
    libc::SYS_epoll_create1,
    libc::SYS_epoll_ctl,
    libc::SYS_epoll_pwait,
    libc::SYS_eventfd2,
    libc::SYS_getsockopt,
    libc::SYS_pipe2,
    libc::SYS_ppoll,
    libc::SYS_pselect6,
    libc::SYS_timerfd_create,
    libc::SYS_timerfd_settime,
    // Details about this process and the system.
    libc::SYS_getegid,
    libc::SYS_geteuid,
    libc::SYS_getgid,
    libc::SYS_getpid,
    libc::SYS_getppid,
    libc::SYS_getrandom,
    libc::SYS_getrusage,
    libc::SYS_gettid,
    libc::SYS_getuid,
    libc::SYS_sysinfo,
    libc::SYS_uname,
    // Older forms of the calls above, which newer architectures don't have.
    #[cfg(target_arch = "x86_64")]
    libc::SYS_access,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_arch_prctl,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_dup2,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_epoll_wait,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_getrlimit,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_lstat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_pipe,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_poll,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_readlink,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_select,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_stat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_time,
];
