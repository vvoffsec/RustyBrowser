# Sandbox

The goal: a page that takes over its content process still can't read files, start programs, or reach the network except by asking the browser process.

| System | Status |
| --- | --- |
| Linux | Done, and tested against escape attempts |
| macOS | Done, and tested against escape attempts |
| Windows | Done, and tested against escape attempts |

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

The code is in `src/sandbox/windows.rs`. Windows can only put a process in a real sandbox at the moment it starts, and Servo starts content processes in the normal way. So the process that Servo starts is only a launcher. It starts the same command again in the sandbox, and ends. The sandboxed process:

- runs in an AppContainer without capabilities, so it can't use the network or open personal files, other processes or other programs' pipes. Each process gets an AppContainer of its own, so they can't reach each other either. The AppContainer exists only while the process runs, and leaves nothing behind in Windows.
- gets a nearly empty environment, and only the handles it needs.
- can't start other processes.
- has the Windows mitigations turned on that Servo can work with. JavaScript needs to create code while it runs, so that one stays allowed.

### Our copy of `ipc-channel`

Servo's processes send each other channels and shared memory through the `ipc-channel` crate. On Windows, a process that sends one opens the receiving process and puts a handle there. The right to do that also gives full control over the other process, so a content process with that right could take over the browser.

`vendor/ipc-channel` is version 0.23.2 with three changes for Windows. The first is a broker in the browser process that passes handles on. A sender gives its handle to the broker and gets a random ticket, and the receiver trades the ticket for the handle. The second is that a sandboxed process makes its channels as pipes without a name, because Windows refuses the usual names there. The third fixes a crash when a program closes a set of channels just as a message arrives. Other systems don't have these problems and use the code unchanged. The changes should be offered to the Servo project, so that we can drop our copy.

The other changed copy, `vendor/surfman`, has nothing to do with the sandbox: it makes sure that computers with only Intel graphics don't draw in software.

Known limits:

- A sandboxed process can still make window system calls, which are a large part of the Windows kernel. Browsers like Chrome turn those off for pages. That needs a program that doesn't load the window libraries.
- An AppContainer can read files that every app may read, such as those in the Windows folder.
- If a message with a channel in it is never received, the broker keeps that channel open until the browser ends.
- Servo's memory reports stop working after the first content process ends, because Servo expects the launcher to be the content process. Nothing in RustyBrowser uses those reports.

## Requests to the browser process

The sandbox stops a hacked page from acting directly, but the page can still ask the browser process to act for it. So the browser process remembers which site it started each content process for, and checks every request against that. A site is a registered domain, such as `example.com` with everything under it. People who share a domain, such as on `github.io`, count as separate sites.

Servo doesn't do this itself, so it's in our changed copy of its `servo-constellation` crate, `vendor/servo-constellation`. Instead of the browser's own channels, a content process gets channels to a checkpoint, `gate.rs`, that runs in the browser process. The checkpoint:

- only passes on requests for cookies, storage and files of the process's own site. Cookies that are meant only for servers are never handed out.
- only lets a process load pages of its own site. When a page is redirected to another site, the browser process continues in another content process.
- makes sure that requests to other sites say truthfully where they come from, and asks the other site first where the web's rules say so.
- holds back answers with pages and data that another site didn't agree to share. Images, scripts, styles and media can still be used without that agreement, as on every browser (`private_answers.rs`).
- refuses messages that only the browser itself should send.

The browser process also checks what a content process says about pages and frames, so that it can only speak for its own (`page_messages.rs`).

Known limits:

- The `http` and `https` pages of a site share a process.
- Answers to a process's own requests can contain cookies of its own site that are meant only for servers.
- A few messages aren't tied to a site yet, such as those for drawing, the clipboard and message ports.
- After a redirect to another site, a page's rules about what its frames may load are only checked for the site, not for the full address.

## Tests

`cargo test` runs a list of escape attempts once inside the sandbox and once outside it, to show that each attempt really works when nothing stops it. `tests/checkpoint.rs` sends the checkpoint what a hacked page could send. `cargo test --test page -- --ignored` opens a browser window and checks that a page and a frame still work after redirects to other sites.
