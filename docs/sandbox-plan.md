# Sandbox

The goal: a page that takes over its content process still can't read files, start programs, or reach the network except by asking the browser process.

| System | Status |
| --- | --- |
| Linux | Done, and tested against escape attempts |
| macOS | Written, being tested on GitHub's Macs |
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

## macOS

The code is in `src/sandbox/macos.rs`. A content process restarts itself with a nearly empty environment, then enters a Seatbelt profile that denies everything by default. The profile allows:

- reading the parts of macOS that are the same on every Mac, fonts and time zones, but writing nothing
- looking up the Mach service that leads to the browser process, and the system's two font services
- reading a short list of facts about the processor, the memory and the macOS version

Apple marks the function that applies the profile as deprecated, but offers no other way to do this, and other browsers depend on it too.

Known limit: fonts outside `/System/Library`, `/Library/Fonts` and `~/Library/Fonts` can't be used, such as those that some font managers add.

## Windows

The process can lower its own integrity level and turn on mitigation policies. A full sandbox needs a restricted token or AppContainer, which must be set when the process is created, and Servo does that part. The best route is a hook in Servo that lets the embedder start the process, offered to the Servo project so that we don't have to maintain a fork.

## Tests

`cargo test` runs a list of escape attempts on Linux and macOS, once inside the sandbox and once outside it, to show that each attempt really works when nothing stops it. `cargo test --test page -- --ignored` opens a browser window and checks that a page, and a frame from another site, still work.

## The next gap: requests to the browser process

The sandbox stops a hacked page from acting directly, but it can still ask the browser process to act for it. The browser process needs to remember which site each content process belongs to, and refuse requests about any other site, such as for its cookies. Until it does, separate processes don't fully protect one site's data from another. That is a change inside Servo.
