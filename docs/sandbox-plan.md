# Sandbox

The goal: a page that takes over its content process still can't read files, start programs, or reach the network except by asking the browser process.

| System | Status |
| --- | --- |
| Linux | Done, and tested against escape attempts |
| macOS | Not started: pages run in separate processes, but without a sandbox |
| Windows | Not started: pages run in separate processes, but without a sandbox |

## Processes

Servo starts one content process for each site in a tab, by running our own executable with `--content-process`. A frame from another site gets its own process too. A site is a registrable domain, so `a.example.com` and `b.example.com` share a process.

We don't use Servo's own sandbox option. It has no code for Windows or ARM, and [an open Servo issue](https://github.com/servo/servo/issues/48185) reports that it doesn't work. Instead, `main` locks the process down before it calls `servo::run_content_process`, so nothing from the web is loaded earlier.

## Linux

The code is in `src/sandbox/linux.rs`. A content process:

1. Restarts itself with a nearly empty environment, because environment variables often hold keys and passwords.
2. Uses Landlock to give up all file access except reading fonts, time zones, processor details and its own `/proc` entry.
3. Uses seccomp to allow only a short list of system calls. New processes, new connections, network sockets and signals to other processes are all refused.

RustyBrowser needs Linux 5.13 or later with Landlock, and refuses to start without it.

Known limits:

- A hacked page can still find out whether a file exists, and its size, but not read it. Landlock doesn't cover that.
- Fonts in folders that aren't on the list in `READABLE_PATHS` can't be used.

## macOS and Windows

- **macOS:** a Seatbelt profile that denies by default, applied in the same place as on Linux, for Intel and Apple Silicon. Apple marks the C interface as deprecated, though browsers still depend on it.
- **Windows:** the process can lower its own integrity level and turn on mitigation policies. A full sandbox needs a restricted token or AppContainer, which must be set when the process is created, and Servo does that part. The best route is a hook in Servo that lets the embedder start the process, offered to the Servo project so that we don't have to maintain a fork.

## The next gap: requests to the browser process

The sandbox stops a hacked page from acting directly, but it can still ask the browser process to act for it. The browser process needs to remember which site each content process belongs to, and refuse requests about any other site, such as for its cookies. Until it does, separate processes don't fully protect one site's data from another. That is a change inside Servo.
