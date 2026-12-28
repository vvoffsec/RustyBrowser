# Sandbox plan

The goal: a page that takes over its content process still can't read files, start programs, or reach the network except by asking the browser process.

## Where Servo 0.9.0 stands

Servo can already run web content in separate processes, and RustyBrowser turns that on. Servo's own sandbox option is not enough for us:

- It is off by default.
- Its code covers only Linux and macOS on Intel and AMD processors. On Windows and on ARM, including Apple Silicon, the content process starts with no sandbox.
- It relies on the `gaol` crate, and [an open Servo issue](https://github.com/servo/servo/issues/48185) reports that sandboxing doesn't currently work and that `gaol` looks unmaintained.

## Approach

Servo starts content processes by running our own executable with `--content-process`. That gives us a place to act before any web content is loaded, without changing Servo: `main` can lock the process down and only then call `servo::run_content_process`.

| System | Lock-down applied by the content process to itself | Limits |
| --- | --- | --- |
| Linux | Landlock for files, seccomp for system calls, `no_new_privs` | Must run before any other thread starts. Landlock needs kernel 5.13 or later. |
| macOS | A Seatbelt profile that denies by default, on Intel and Apple Silicon | Apple marks the C interface as deprecated, though browsers still depend on it. |
| Windows | Low integrity level, process mitigation policies, and a job object | Weaker than a sandbox set up by the parent. A restricted token or AppContainer has to be applied when the process is created, and Servo does that part. |

A full Windows sandbox therefore needs a change to how Servo starts processes. The best route is a hook in Servo that lets the embedder start the process, offered to the Servo project so that we don't have to maintain a fork.

## Steps

1. Record what a content process really needs on each system: files, fonts, system calls and IPC.
2. Add the lock-down for Linux, then macOS, then the partial one for Windows.
3. Add tests that run inside a locked-down content process and try to read a file, open a network connection and start a program. Each must fail, on every system.
4. If the lock-down can't be applied, refuse to load pages instead of continuing without it.
5. Propose the process-start hook to Servo, then use it for AppContainer on Windows.

Separate from the sandbox, sites also need to be isolated from each other, so one site's process never holds another site's data. That needs its own investigation of how Servo assigns pages to processes.
