# Sandbox

The goal: a page that takes over its content process still can't read files, start programs, or reach the network except by asking the browser process.

| System | Status |
| --- | --- |
| Linux | Done, and tested against escape attempts |
| macOS | Done, and tested against escape attempts |
| Windows | Done, and tested against escape attempts |

## Processes

Servo starts one content process for each site in a tab, by running our own executable with `--content-process`. A frame from another site gets its own process too. A site is a registrable domain, so `a.example.com` and `b.example.com` share a process.

When a content process ends unexpectedly, the browser process notices at once, because a channel between the two closes. That also works on Windows, where the process that Servo started has ended long before. The browser process then closes the pages of that process and shows a crash page in their place, or only in the frame if the page around it is in another process. The crash page:

- runs in a new content process for the same site, with the same sandbox, so a page that pretends to crash gains nothing. On Linux and macOS, a process that closes the channel but keeps running is ended.
- always has the same text (`vendor/servo-constellation/crash.html`), without anything from the page.
- only loads the page again when someone asks for it. If the crash page itself crashes, it isn't replaced.

We don't use Servo's own sandbox option. It has no code for Windows or ARM, and [an open Servo issue](https://github.com/servo/servo/issues/48185) reports that it doesn't work. Instead, `main` locks the process down before it calls `servo::run_content_process`, so nothing from the web is loaded earlier.

## Linux

The code is in `src/sandbox/linux.rs`. A content process:

1. Restarts itself with a nearly empty environment, because environment variables often hold keys and passwords.
2. Closes all files that it got from the browser, except its input and output. These are empty (`/dev/null`), and errors go through a pipe to the browser.
3. Uses Landlock to give up all file access except reading fonts, time zones and processor details. In `/proc`, it can only read one memory setting.
4. Has the system end it together with the browser, and can't undo that.
5. Uses seccomp to allow only a short list of system calls. New processes, new connections, network sockets and all signals but the one for its own crash are refused.

RustyBrowser needs Linux 5.13 or later with Landlock, and refuses to start without it.

Known limits:

- A hacked page can still find out whether a file or a process exists, how large a file is and where a symbolic link points, but not read files. Landlock doesn't cover that.
- Fonts in folders that aren't on the list in `READABLE_PATHS` can't be used.

## macOS

The code is in `src/sandbox/macos.rs`. A content process restarts itself with a nearly empty environment, then enters a Seatbelt profile that denies everything by default. The profile allows:

- reading the parts of macOS that are the same on every Mac, fonts and time zones, but writing nothing
- looking up the Mach service that leads to the browser process, and the system's two font services
- reading a short list of facts about the processor, the memory and the macOS version

Apple marks the function that applies the profile as deprecated, but offers no other way to do this, and other browsers depend on it too.

Known limits:

- Fonts outside `/System/Library`, `/Library/Fonts` and `~/Library/Fonts` can't be used, such as those that some font managers add.
- A content process watches by itself whether the browser is still there, because macOS has no other way. A hacked page can stop that and keep running after the browser closes, without the channels to it.

## Windows

The code is in `src/sandbox/windows.rs`. Windows can only put a process in a real sandbox at the moment it starts, and Servo starts content processes in the normal way. So the process that Servo starts is only a launcher. It starts the same command again in the sandbox, and ends. The sandboxed process:

- runs in an AppContainer without capabilities, so it can't use the network or open personal files, other processes or other programs' pipes. Each process gets an AppContainer of its own, so they can't reach each other either. The AppContainer exists only while the process runs, and leaves nothing behind in Windows.
- gets a nearly empty environment, and only the handles it needs.
- can't start other processes.
- has the Windows mitigations turned on that Servo can work with. JavaScript needs to create code while it runs, so that one stays allowed.

### How handles get to other processes

Servo's processes send each other channels and shared memory through the `ipc-channel` crate. On Windows, a process that sends one opens the receiving process and puts a handle there. The right to do that also gives full control over the other process, so a content process with that right could take over the browser.

Our copy of the crate, `vendor/ipc-channel`, has three changes for this. The first is a broker in the browser process that passes handles on. A sender gives its handle to the broker and gets a random ticket, and the receiver trades the ticket for the handle. The broker only takes shared memory and pipes like those of our channels. The second is that a sandboxed process makes its channels as pipes without a name, because Windows refuses the usual names there. The third fixes a crash when a program closes a set of channels just as a message arrives. Other systems don't have these problems. The next section has the changes for all systems.

Another changed copy, `vendor/surfman`, has nothing to do with the sandbox: it makes sure that computers with only Intel graphics don't draw in software.

Known limits:

- A sandboxed process can still make window system calls, which are a large part of the Windows kernel. Browsers like Chrome turn those off for pages. That needs a program that doesn't load the window libraries.
- An AppContainer can read files that every app may read, such as those in the Windows folder.
- If a message with a channel or shared memory in it is never received, the broker keeps that open until the browser ends. A process can only leave 10,000 of its own there.

## Messages between processes

All channels between the browser process and content processes go through `vendor/ipc-channel`, version 0.23.2 with our changes. A hacked page can send any bytes on them, or stop reading. In the browser process, one thread receives the messages of most channels, so a problem with one message must not affect the others. Our copy:

- refuses values with more than 256 levels, lists that are longer than their message could hold, and small messages that would need a lot of memory (`decode.rs`). The messages of normal pages have about 10 levels.
- skips messages that aren't valid, and checks the size of shared memory before using it. Shared memory that takes less space than it says is refused.
- on Windows, only reads from a pipe that no other process can still read from. The system reports these reads to nobody else.
- receives one message at a time, or on Linux about 4 MB, before it looks at all channels again. A channel that sends a message larger than 256 KB gets its messages from a second thread from then on, so that copying them doesn't hold up the others (`router.rs`).
- keeps receiving when the code that handles a message panics. Only the channel of that message closes (`router.rs`).
- never makes the browser process wait for a content process (`send_queue.rs`). Messages that a channel has no space for wait in the browser process, and are sent later in the same order. When more than 128 MB is waiting on one channel, or 512 MB on all of them, the channel is given up. Shared memory counts too, also the part that the system has already taken. If it was the main channel of a page, its process is ended and the crash page appears. `main` turns this on, and content processes still wait for the browser.
- only accepts the content process that was just started on the channel that this process reports to. Other programs can see the name of that channel and could be faster. On Windows, the program that connects is our own launcher.

Release builds check for numbers that become too large, like test builds do. In a measurement with some of the crates that Servo uses, this took up to 10% more time. The crate that draws SVG images took five times as long, so it's left out.

The changes should be offered to the Servo project, so that we can drop our copy.

Known limits:

- A single message can be up to 1 GB, and shared memory too.
- On Windows, a pipe can't move to another thread, so a large message there still holds up the other channels while it's copied. Elsewhere, this can happen once for each channel.
- On macOS, the system itself keeps up to 1,024 messages for each channel, however large they are. Those don't count for the limits above.
- On Linux, the number of files that are on their way in messages is limited for all processes of a user together. At the limit, messages with files have to wait.
- On Windows, a content process that doesn't read its messages keeps running after its channel is given up, because the browser process only knows its launcher. The page stays as it is until its tab is closed.

## What the person sees

The window title is the only place that shows which site a page is from, until there is an address bar. It starts with the registered domain in square brackets, and pages can't put square brackets in their own part of the title. International names stay in the form with `xn--`, because many letters look the same.

The title of the page comes from the constellation, which knows which page a tab shows, and always before a new address. So the title and the address belong to the same page.

`src/shown_text.rs` removes control characters, and characters that change the direction of text, from what pages can put in the title or in the browser's log. What a content process prints goes through `vendor/servo-constellation/page_log.rs`, which does the same, marks each line with the number of the process, and stops after 10 MB.

Known limits:

- Pages of the same registered domain look the same in the title.
- A website can open a `data:` page. The title then says `data` instead of the site.
- Text that a person copies from a page reaches the clipboard unchanged, as in other browsers.

## Requests to the browser process

The sandbox stops a hacked page from acting directly, but the page can still ask the browser process to act for it. So the browser process remembers which site it started each content process for, and checks every request against that. A site is a registered domain, such as `example.com` with everything under it. People who share a domain, such as on `github.io`, count as separate sites. The list of these domains is in our copy of `servo-default-resources` and [has to be kept current](../vendor/README.md#the-list-of-shared-domains): on a shared domain that is missing there, everyone counts as one site.

Servo doesn't do this itself, so it's in our changed copy of its `servo-constellation` crate, `vendor/servo-constellation`. Instead of the browser's own channels, a content process gets channels to a checkpoint, `gate.rs`, that runs in the browser process. The checkpoint:

- only passes on requests for cookies, storage and files of the process's own site. Cookies that are meant only for servers are never handed out.
- only lets a process use what the browser keeps under an id if it belongs to the process or its site, such as the states of the back and forward buttons (`claims.rs`) and permissions to read a file.
- only lets a process load the pages that the browser gave it, each once, with the address, content, referrer and origin that the browser knows (`given_loads.rs`).
- only follows a redirect that a server really sent. When it leads to another site, the browser process continues in another content process, which gets nothing that belongs to the first page.
- makes sure that all other requests say truthfully which site, page and tab they come from, and asks the other site first where the web's rules say so. Websites can only load `http`, `https`, `ws`, `wss`, `data` and `blob` addresses and `about:blank`.
- holds back answers with pages and data that another site didn't agree to share, and headers that aren't for the page (`private_answers.rs`). Images, scripts, styles and media can still be used without that agreement, as on every browser.
- never shows an answer as a page if the server says that it's a file to save, or that it has no known type and shouldn't be guessed. There are no downloads yet, so nothing happens then, and a frame stays empty.
- limits how many requests of a process run at once, how much may wait for a process that doesn't take its answers (`answers.rs`), and how much a process can have the browser keep for it.
- passes on the answers about cookies, storage and files itself, so that a page that doesn't read them only holds up itself (`page_answers.rs`).
- refuses messages that only the browser itself should send.

The browser process also checks what a content process says about pages and frames, so that it can only speak for its own (`page_messages.rs`). New pages and frames need ids that were never used before, and new frames and tabs start out empty. A page can only look at, focus or send messages to pages in its own tab or in tabs that belong together with it, and only the main page can close its tab. What a content process can make the browser process remember, such as the history of a tab, has a limit. There are also checks for:

- **New page loads** (`page_loads.rs`). A page can only start what a link or a form could, in its own name, and the next site sees only as much of the referrer as the rules allow. A sandboxed frame, and every frame inside it, runs in a process without access to the site's data, whatever its process says about the sandbox.
- **Data in messages** (`posted_data.rs`). The page that gets it relies on finding every file, port or other object that the data is about, so data that isn't complete is refused.
- **Message ports and broadcast channels** (`ports.rs`). A process can only use ports that it made or that were sent to it, also when a port moves on to another site or travels inside a message to another port. Broadcasts stay within the site.
- **The window around the page** (`embedder_messages.rs`). A process can only change the tabs that it has a page in. Only the main page of a tab can set the icon, show dialogs or ask for permissions, and only once the address bar shows its site. Frames from other sites can't. What RustyBrowser doesn't use, such as notifications and locations, is refused.
- **The clipboard.** A process can read it once each time the person presses Ctrl+V in its page, and write to it after Ctrl+C or Ctrl+X. On macOS it's the Command key. Both have to happen within five seconds.
- **Drawing** (`paint_messages.rs`, `display_lists.rs`). A process can only draw its own pages, and only with images and fonts that were made for it. A frame can only be shown in the page that it belongs to. What a page wants to draw is checked before the browser draws it, and a page that draws faster than the browser can keep up with has to wait.
- **Reports about memory, time and hanging pages.** Content processes can neither ask for them nor add to them, because they tell about the pages of all sites.
- **Fonts** (`font_messages.rs`). A font from the web is checked and written anew before the browser opens it.

Servo draws canvases in the browser process. Here, each content process draws its own (`canvases.rs`), and only the finished pictures go to the browser process, with the same checks as other images.

Each site has its own part of the web cache. An answer is only used again for the same site, in a tab whose main page is from the same site as before. So a page and its frames from other sites share nothing, and a frame shares nothing with the same frame in a page of another site. The site that asks counts with `http` or `https`. For every request, the checkpoint says which site the main page is from, whatever the content process says. Sandboxed frames, files and pages without a site have a part for their process alone, and so do requests that could belong to several pages. The same goes for what the browser remembers about which requests another site allows.

The web cache also keeps answers to requests with cookies or passwords apart from answers to requests without them, and never uses one in place of the other. When it asks for a new answer in the background, the cookies are picked anew for each address, also after a redirect. That's in our changed copy of Servo's network crate, `vendor/servo-net`.

The pages of a site share a process, also when they have different origins, such as `a.example.com` and `b.example.com`. There, only the page code keeps them apart. Our copy of Servo's page code, `vendor/servo-script`, takes the origin, the referrer and the rules of a new load from the page that asks for it. So a `javascript:` address only runs in a page of the same origin, whichever way it's opened.

Each address and state in the history of a tab belongs to the page that made it (`session_history.rs`). When another page takes its place, also because the server now sends the browser somewhere else, the new page only gets the current entry. The others stay with the old page, which loads again when someone goes back to it. Besides that, both the browser process and the page code only take an address from the history if it has the origin of the page.

Known limits:

- The `http` and `https` pages of a site share a process.
- If the type and the first bytes of an answer from another site don't show that it's private, the page's process gets it, as in Chrome. Sites can prevent that with the `Cross-Origin-Resource-Policy` header.
- Each request takes up to four open files in the browser process, which asks the system for 8192. Several hacked pages together could use them up.
- When a server asks for a sandbox itself, with a `Content-Security-Policy` header, the page still runs in the normal process of its site. The browser process chooses the process before that answer arrives.
- When someone goes back to a frame that has to load again, the referrer rules of its `iframe` element aren't applied again. The normal rules are.
- A request from a style sheet of another site doesn't say where it comes from (`Referer`).
- What a page preloads is loaded a second time when the page uses it.
- A site keeps at most 1000 states for the back and forward buttons. After that the oldest ones are lost. There's no limit for all sites together.
- A page that is loaded again when someone goes back to it doesn't get the state that it had saved for that address.
- Service workers don't work, even with their preference on. The checkpoint doesn't cover them yet, so it refuses them.
- A page that nests more than 500 effects, 2000 scrolling or moving parts or 1000 clips isn't drawn, or keeps its last picture. The browser can't draw much deeper safely.
- If a page is too busy to handle Ctrl+V within five seconds, nothing is pasted.
- A hacked page can keep its process running after its tab is closed or after it pretends to crash, until the browser closes, with the access it already had.
- Messages that wait for a message port on its way to another page have no limit yet, so a page can make the browser process use a lot of memory.
- A hacked page can say that a person clicked when it opens another site.
- After a redirect to another site, a page's rules about what its frames may load are only checked for the site, not for the full address.

## Tests

`cargo test` runs a list of escape attempts once inside the sandbox and once outside it, to show that each attempt really works when nothing stops it. `tests/checkpoint.rs` sends the checkpoint what a hacked page could send. `tests/channels.rs` sends messages that aren't valid, and starts a second process that doesn't read its messages. `tests/broker.rs` hands the broker on Windows what an honest process wouldn't. `cargo test --test page -- --ignored` opens a browser window and checks that a page and a frame still work after redirects to other sites, that they can send each other message ports and data, that scripts for another page only run if it has the same origin, that sandboxed frames, forms, quick navigations, the history and canvases work, that a page never gets the address or the history of another one, that going back and forward leads to the right pages, that only the page or frame that crashes is replaced, that a site gets nothing from the web cache of another but still uses its own, that answers to requests with and without cookies are kept apart, and that cookies don't follow a redirect to another site. On Linux, it also stops the process of a frame, to see that the browser goes on and replaces the frame, reads the window title while pages change it, and checks what page processes get from the browser and that they end with it.
