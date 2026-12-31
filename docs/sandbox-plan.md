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

- runs in a new content process for the same site, with the same sandbox, so a page that pretends to crash gains nothing. A process that closes the channel but keeps running is ended.
- always has the same text (`vendor/servo-constellation/crash.html`), without anything from the page.
- only loads the page again when someone asks for it. If the crash page itself crashes, it isn't replaced.

When the last page of a content process is closed, the process is asked to end. Busy and hacked ones may not, so the browser process ends them after five seconds.

We don't use Servo's own sandbox option. It has no code for Windows or ARM, and [an open Servo issue](https://github.com/servo/servo/issues/48185) reports that it doesn't work. Instead, `main` locks the process down before it calls `servo::run_content_process`, so nothing from the web is loaded earlier.

## Linux

The code is in `src/sandbox/linux.rs`. A content process:

1. Restarts itself with a nearly empty environment, because environment variables often hold keys and passwords.
2. Closes all files that it got from the browser, except its input and output. These are empty (`/dev/null`), and errors go through a pipe to the browser.
3. Uses Landlock to give up all file access except reading fonts, time zones and processor details. In `/proc`, it can only read one memory setting.
4. Has the system end it together with the browser, and can't undo that.
5. Uses seccomp to allow only a short list of system calls. New processes, new connections, network sockets and all signals but the one for its own crash are refused. So is urgent data on the sockets that it has.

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
- can read Microsoft's C++ runtime beside the program, which a release has there. The browser gives that permission when it starts. Windows only takes the runtime from there if the computer doesn't have it.
- has the Windows mitigations turned on that Servo can work with. JavaScript needs to create code while it runs, so that one stays allowed.

The browser process can only end the launcher directly, which has ended by then. So the broker, described below, also keeps a handle to each sandboxed process with the right to end it.

### How handles get to other processes

Servo's processes send each other channels and shared memory through the `ipc-channel` crate. On Windows, a process that sends one opens the receiving process and puts a handle there. The right to do that also gives full control over the other process, so a content process with that right could take over the browser.

Our copy of the crate, `vendor/ipc-channel`, has three changes for this. The first is a broker in the browser process that passes handles on. A sender gives its handle to the broker and gets a random ticket, and the receiver trades the ticket for the handle. The broker only takes shared memory and pipes like those of our channels. The second is that a sandboxed process makes its channels as pipes without a name, because Windows refuses the usual names there. The third fixes a crash when a program closes a set of channels just as a message arrives. Other systems don't have these problems. The next section has the changes for all systems.

Another changed copy, `vendor/surfman`, has nothing to do with the sandbox: it makes sure that computers with only Intel graphics don't draw in software.

Known limits:

- A sandboxed process can still make window system calls, which are a large part of the Windows kernel. Browsers like Chrome turn those off for pages. That needs a program that doesn't load the window libraries.
- An AppContainer can read files that every app may read, such as those in the Windows folder.
- If a message with a channel or shared memory in it is never received, the broker keeps that open until the browser ends. A process can only leave 10,000 of its own there.

## Messages between processes

All channels between the browser process and content processes go through `vendor/ipc-channel`, version 0.23.2 with our changes. A hacked page can send any bytes on them, or stop reading. In the browser process, one thread receives the messages of many channels, and those to the checkpoint each have a thread of their own. A problem with one message must not affect the others. Our copy:

- refuses values with more than 256 levels, lists that are longer than their message could hold, and small messages that would need a lot of memory (`decode.rs`). The messages of normal pages have about 10 levels.
- skips messages that aren't valid, and checks the size of shared memory before using it. Shared memory that takes less space than it says is refused. On macOS, so is any with a file behind it, because the file could be shorter. On Linux and Windows, copies of it in a process share one mapping, so making one needs nothing that could run out.
- on Windows, only reads from a pipe that no other process can still read from. The system reports these reads to nobody else.
- receives one message at a time, or on Linux about 4 MB, before it looks at all channels again. A channel that sends a message larger than 256 KB gets its messages from a second thread from then on, so that copying them doesn't hold up the others (`router.rs`).
- keeps receiving when the code that handles a message panics. Only the channel of that message closes (`router.rs`).
- never makes the browser process wait for a content process (`send_queue.rs`). Messages that a channel has no space for wait in the browser process, and are sent later in the same order. When more than 128 MB is waiting on one channel, or 512 MB on all of them, the channel is given up. Shared memory counts too, also the part that the system has already taken. If it was the main channel of a page, its process is ended and the crash page appears. `main` turns this on, and content processes still wait for the browser.
- only accepts the content process that was just started on the channel that this process reports to. Other programs can see the name of that channel and could be faster. On Windows, the program that connects is our own launcher. The browser process stops waiting when the new process ends early, or after a minute, and then ends it.

Release builds check for numbers that become too large, like test builds do. In a measurement with some of the crates that Servo uses, this took up to 10% more time. The crate that draws SVG images took five times as long, so it's left out.

The changes should be offered to the Servo project, so that we can drop our copy.

Known limits:

- A single message can be up to 1 GB, and shared memory too.
- On Windows, a pipe can't move to another thread, so a large message there still holds up the other channels while it's copied. Elsewhere, this can happen once for each channel.
- On macOS, the system itself keeps up to 1,024 messages for each channel, however large they are. Those don't count for the limits above.
- On Linux, the number of files that are on their way in messages is limited for all processes of a user together. At the limit, messages with files have to wait.

## What the person sees

The bar at the top of the window shows which site a page is from. The browser process draws it from what it knows itself, and pages only get the room below. The site stands out from the rest of the address, always fits, and changes together with the page. While the person types there, no key reaches a page. The window title also starts with the registered domain in square brackets, and pages can't put square brackets in their own part of the title. International names stay in the form with `xn--`, because many letters look the same.

The title of the page comes from the constellation, which knows which page a tab shows, and always before a new address. So the title and the address belong to the same page.

`src/shown_text.rs` removes control characters, and characters that change the direction of text, from what pages can put in the title or in the browser's log. What a content process prints goes through `vendor/servo-constellation/page_log.rs`, which does the same, marks each line with the number of the process, and stops after 10 MB of a process or 100 MB of all together. The browser's own log stops after 100 MB.

Known limits:

- Pages of the same registered domain look the same in the title.
- A website can open a `data:` page. The title then says `data` instead of the site.
- Text that a person copies from a page reaches the clipboard unchanged, as in other browsers.

## Requests to the browser process

The sandbox stops a hacked page from acting directly, but the page can still ask the browser process to act for it. So the browser process remembers which site it started each content process for, and checks every request against that. A site is a registered domain, such as `example.com` with everything under it. People who share a domain, such as on `github.io`, count as separate sites. The list of these domains is in our copy of `servo-default-resources` and [has to be kept current](../vendor/README.md#the-list-of-shared-domains): on a shared domain that is missing there, everyone counts as one site.

Servo doesn't do this itself, so it's in our changed copy of its `servo-constellation` crate, `vendor/servo-constellation`. Instead of the browser's own channels, a content process gets channels to a checkpoint, `gate.rs`, that runs in the browser process. The checkpoint:

- only passes on requests for cookies, storage and files of the process's own site. Cookies that are meant only for servers are never handed out. The network code ignores a cookie whose name and value have more than 4,096 bytes together.
- only lets a process use what the browser keeps under an id if it belongs to the process or its site, such as the states of the back and forward buttons (`claims.rs`) and permissions to read a file. An origin without a name, such as that of a sandboxed page, belongs to the first process that uses it. So another one that hears of it, for example with a message, can't read files with it.
- only lets a page that was opened from a file on the computer read that file, and no other.
- only lets a new page have the text encoding of the page around it if both have the same origin.
- only lets a process load the pages that the browser gave it, each once, with the address, content, referrer and origin that the browser knows (`given_loads.rs`).
- only follows a redirect that a server really sent. When it leads to another site, the browser process continues in another content process, which gets nothing that belongs to the first page.
- makes sure that all other requests say truthfully which site, page and tab they come from, and asks the other site first where the web's rules say so. No request can use TRACE, whose answer can show cookies that are only for servers. A WebSocket only gets the address that was checked. Websites can only load `http`, `https`, `ws`, `wss`, `data` and `blob` addresses and `about:blank`, and no server can have a name with more than 253 characters.
- holds back answers with pages and data that another site didn't agree to share, and headers that aren't for the page (`private_answers.rs`). Images, scripts, styles and media can still be used without that agreement, as on every browser. A style sheet of another site has to have the type `text/css`.
- never shows an answer as a page if the server says that it's a file to save, or that it has no known type and shouldn't be guessed. A type still counts if only its parameters can't be read, and a type that can't be read at all is taken for text, so text never runs as a page. XML only opens as a page if it has one of the usual types for that. Other kinds, such as news feeds, are shown as text. What isn't shown becomes a download, and the process of the page gets nothing of it. The page that was there stays.
- limits how many requests of a process, and of all of them together, run at once. A process with only a few can always start another. It also limits how much may wait for a process that doesn't take its answers (`answers.rs`), and how much a process can have the browser keep for it.
- tells a process which ads to hide only for an address of its own site, because the answer shows if the person turned blocking off there. A page can ask about 10,000 classes and ids at once. The search only looks at the first 1,024 characters of an address, and stops where a word comes for the fourth time. Also, a process has to wait while 16 of its messages are unread in one of its channels, or while 64 wait for the thread that all tabs share. A message about the sizes of frames, or about ports that have moved, can list at most 10,000.
- passes on the answers about cookies, storage and files itself, so that a page that doesn't read them only holds up itself (`page_answers.rs`).
- refuses messages that only the browser itself should send, and those for features that are turned off by a preference, as service workers, IndexedDB, the Cache API, the storage manager and the cookie store are.

The browser process also checks what a content process says about pages and frames, so that it can only speak for its own (`page_messages.rs`). New pages and frames need ids that were never used before, and new frames start out empty. A page can only look at, focus or send messages to pages in its own tab or in tabs that belong together with it, and only the main page can close its tab. A page that is only in the history can't change the tab, its history or other pages, scroll them, or ask which pages came after it. No page can ask for the origin of another one that isn't around it. A message that a page without a named origin sends to its own origin stays in its process. What a content process can make the browser process remember, such as the history of a tab, has a limit. The window only gets the current address and the number of entries, and only when one of them changes. There are also checks for:

- **New page loads** (`page_loads.rs`). A page can only start what a link or a form could, in its own name, and the next site sees only as much of the referrer as the rules allow, and a `data:` page nothing. It can only say that a person clicked if the browser passed a click, a tap or a key on to its process within the last five seconds. A sandboxed frame, and every frame inside it, runs in a process without access to the site's data, whatever its process says about the sandbox. If a page limits where its forms may go or what its frames may show, that counts for every way to get there, and after a redirect too.
- **Data in messages** (`posted_data.rs`). The page that gets it relies on finding every file, port or other object that the data is about, so data that isn't complete is refused, and so is a picture with another size than it says.
- **Blobs.** The browser process keeps a copy of a blob for each `blob:` address, and only until the address or the page that made it is gone. Whatever a process leaves behind ends with it, but a load that is already running goes on. A process can only let go of its own blobs.
- **Message ports and broadcast channels** (`ports.rs`). A process can only use ports that it made or that were sent to it, also when a port moves on to another site or travels inside a message to another port. Messages wait in the browser process while their port is on its way to another page. That has a limit for each process, and so do the number of ports and of broadcast channels. When a page closes or its process ends, its ports go too. What it sent before still arrives, up to a limit for all ended processes together. Broadcasts and storage events stay within the site. They are copied for each page on a thread of the process that sends them, so a large one doesn't hold up other sites.
- **The window around the page** (`embedder_messages.rs`). A process can only change the tabs that it has a page in. Only the main page of a tab can set the icon, and only once the address bar shows its site. No page waits for the window's thread, which draws all sites, because the time until it answers would tell what other sites do. So this checkpoint answers for it that there are no permissions yet, and that the window and the screen are as large as the page. What RustyBrowser doesn't use, such as notifications and locations, is refused.
- **What a page opens** (also `embedder_messages.rs`). Lists, menus, colours, the window for files, the whole screen and new tabs need a click, a tap or a key that the browser passed on to that process within the last five seconds, and each is good for one of them. Keys such as Ctrl alone don't count. Only the process of a tab's main page can show a message by itself, once for each page, and then once more after the person did something there. In that process, frames of another origin than the main page don't get to show one. The browser process draws all of these itself, and puts the site's name on questions. A new tab belongs to the process that opened it, which can copy its session storage there once, right after that (`claims.rs`). A page only gets the whole screen or the window for files while the browser's window has the keyboard and the vault asks nothing, because the person may be typing a password into another window. It gives the whole screen back when the vault starts to ask, so that it can't look like the vault afterwards. A page that was left can't use the window any more, and what was pressed in it doesn't count for the next one. A press stays good for a page of the same process in another tab, because the browser doesn't know which one it was for. Questions and new addresses reach the window on different ways, so the window looks up who asks, and drops what comes from a page that was left (`questions.rs`). A new tab stays in the sandbox of the page that opened it until the person enters an address. The pages from before that stay in it, also when the person goes back to them. While a tab waits for a page that the person asked for, the one before can't close it, and what was pressed there doesn't count any more. Otherwise, it could take away the window in which the person types a password for the next one. With `noopener`, the two tabs know nothing of each other, and the new one gets a process of its own.
- **Uploads.** The browser process opens the window for files and passes on only what the person picked. For a whole folder, it asks once more. The window for files is the system's own. On Windows, it runs other programs' additions to the Explorer inside the browser process, as it does in most programs.
- **Files that are dragged into a page** (`questions.rs`, `src/app.rs`). While the person holds files over a page, it only hears that there are some and where, but no names. Once they let go, the browser process keeps the files for that page, which gets them when it asks for files the next time. Only the main page of the tab in front can, not its frames, and only once. If it says that it has no use for them, or shows another page by then, it gets nothing. Folders aren't passed on.
- **Downloads** (`downloads.rs`). A file goes from the network code to the window without passing through a page process. The window writes it on a thread of its own, only into the folder for downloads, under a name without folders, hidden letters or names that the system uses for itself, and never over another file. Until it's complete, its name ends in `.part`. The person's click counts for one file, and for the next one the window asks. Files that can run or change settings need a yes in any case. A page can only name files of its own origin, and only frames whose sandbox allows it can save any.
- **PDFs** (`vendor/pdfjs`). PDF.js shows them, in the process of the site that they're from. It's a script like any other there, not a part of the browser process. Its page has an origin of its own, like a page in a sandbox, so a PDF that takes over PDF.js finds no cookies and no storage of the site. That page can't load anything, only gets the PDF and the files of PDF.js, and doesn't run the scripts in PDFs. Links in a PDF open in a new tab that doesn't know where it came from.
- **Printing** (`embedder_messages.rs`, `src/printing.rs`). A page can only ask for it, and the window decides. It starts right away if the page is in front and the person has just clicked or pressed a key in it. Otherwise there's a question, once for each page. Only the main page of a tab can be printed. The browser process draws each sheet like any other picture of the page, and the system only gets these finished pictures, never something that a page wrote itself. That's why printed text can't be selected in a PDF. While the sheets are drawn, the page is hidden and gets no input, and Escape ends it. A page can take at most 20 seconds for a sheet, and have 300 sheets. The window for printing is the system's own. On Windows, it loads the printer's driver into the browser process, as it does in most programs.
- **The clipboard.** A process can read it once each time the person presses Ctrl+V in its page, and write to it after Ctrl+C or Ctrl+X. On macOS it's the Command key. Both have to happen within five seconds.
- **Drawing** (`paint_messages.rs`, `display_lists.rs`). A process can only draw its own pages, and only with images and fonts that were made for it. The checkpoint makes their numbers, mixed up so that they don't tell how many other sites have. A frame can only be shown in the page that it belongs to. What a page wants to draw is checked before the browser draws it, and a page that draws faster than the browser can keep up with has to wait.
- **Reports about memory, time and hanging pages.** Content processes can neither ask for them nor add to them, because they tell about the pages of all sites.
- **Fonts** (`font_messages.rs`). A font from the web is checked and written anew before the browser opens it.

Servo draws canvases in the browser process. Here, each content process draws its own (`canvases.rs`), and only the finished pictures go to the browser process, with the same checks as other images. The window doesn't wait for them, only the process that draws them does, so it can't stop the window from showing the pages of others.

The browser process also decides which requests are for ads and trackers (`src/blocking.rs`). The network code asks it about each address, also after a redirect, before it looks into the cache or connects to a server. It decides by the site that the checkpoint names for the tab, so a page can't turn blocking off. A blocked request fails as if the server couldn't be reached, and a blocked frame stays empty. The browser's own requests and the page that a tab opens are never blocked. In answers from YouTube, the network code also renames the fields that tell the player which ads to show. It does that while the answer arrives, and the page runs no extra script. Ads that a server puts into the video itself still play. The page process hides the ads that are part of the page itself, so a hacked page can show them again.

Each site has its own part of the web cache. An answer is only used again for the same site, in a tab whose main page is from the same site as before. So a page and its frames from other sites share nothing, and a frame shares nothing with the same frame in a page of another site. The site that asks counts with `http` or `https`. For every request, the checkpoint says which site the main page is from, whatever the content process says. Sandboxed frames, files and pages without a site have a part for their process alone, and so do requests that could belong to several pages, or that come from an origin without a name. The same goes for what the browser remembers about which requests another site allows.

The web cache also keeps answers to requests with cookies or passwords apart from answers to requests without them, and never uses one in place of the other. A page load never gets an answer that was stored for a part of a page, or the other way round, and it matters whether another site started the load. When a server says that a stored answer is still good, the headers that describe or protect its content stay as they were. When it asks for a new answer in the background, the cookies are picked anew for each address, also after a redirect. That's in our changed copy of Servo's network crate, `vendor/servo-net`.

All sites share the network code, so there are limits to how much a server can fill it or keep it busy. The web cache keeps about 256 MB, and 64 MB of that for the tabs of one site. An answer of more than 50 MB isn't stored, and neither is one that arrives while 128 MB for the same site, or 1 GB for all of them, are still on their way, apart from the first 4 MB of each site. The page still gets all of it, and an `integrity` attribute is still checked. Files with that attribute are held back until they're checked, and count apart from the others, so that those can't keep them from loading. A page gets nothing of an answer that it may not read. When nobody needs an answer any more, because the page has closed or stopped it, or after a redirect, its connection ends, even if the server never finishes. Only requests with `keepalive` go on after their process, for at most ten seconds. Parts of files are never stored. For each address, it keeps at most 50 answers that differ by the headers in `Vary`, and doesn't use one again if that list is longer than 1,024 characters. Very long lists and types in headers are read quickly or cut, and times that a server asks for have a limit. A website can't make the browser ask for the password of a proxy.

Connections to servers are kept apart in the same way: requests for different sites, or with and without credentials, never share one, and a new connection never goes on with the TLS session of another site. The address that a server gets never has a user name or password in it.

When a server asks for a user name and a password with status 401, the browser process asks the person, sends them in a header, and remembers them until it ends (`passwords.rs`). They are kept apart like the web cache, and by the origin of the server and what it wrote when it asked. They are forgotten when the server refuses them, which is how people sign out. No page process gets them, and no page can read them in its address, because the sandboxed frames and scripts of others in a page can read that too. If they are typed as a part of an address, they are taken out of it before the page's process hears of the load. In addresses of pictures, frames and the like, they are ignored, because others can choose those and would sign the person in as somebody else.

A body is passed on as the server takes it, so a large upload to a slow server doesn't fill the browser process, whether it comes in pieces or in one. The same goes for what a page sends through a WebSocket: the page's own process keeps what is more than 2 MB, and `bufferedAmount` says how much is left. If more than 128 MB from the tabs of one site wait for servers anyway, or 1 GB from all of them, the connection that sends more is closed. The first 4 MB from a site are always possible, so that others can't stop it. The frames of other sites in a tab have 128 MB together, apart from the page around them, and each of these sites can always have 4 MB. So one message can't be larger than 128 MB. Sandboxed frames, files and pages without a site count as one site here. A WebSocket ends ten seconds after its page is gone, whatever the server still has to take, and ten seconds after the page has closed it, if the server doesn't answer. The network code counts the bytes. If they are more or fewer than the request announces, or if the page cancels the upload or breaks it off, the connection is closed, whatever the content process says. So a server never takes the start of the next request for the rest of a body.

The pages of a site share a process, also when they have different origins, such as `a.example.com` and `b.example.com`. There, only the page code keeps them apart. Our copy of Servo's page code, `vendor/servo-script`, takes the origin, the referrer and the rules of a new load from the page that asks for it. So a `javascript:` address only runs in a page of the same origin, whichever way it's opened, and what it writes stays in the sandbox of that page. A page from a `data:` address gets the `Content-Security-Policy` of the page that opens it, and one from a `blob:` address that of the page that made the address, also when another page opens it. The page process remembers this itself, for its newest 4096 `blob:` addresses. If it doesn't know who made one, the page is shown without scripts. The new page can get another process, so the rules go along with the load, but the browser process drops them if they are about another site. Loads that are only a hint (`prefetch`) need the permission of `default-src` or of another rule about loads, and a document that isn't in a tab, such as one that a script has parsed, loads no links, images, media, tracks or style sheets. A sandbox that a server asks for ends with its page, but a window keeps the one that it was opened with. A page can open addresses in itself, in the frames inside it, in pages of its own origin and in the windows that belong to it, but not in the frame next to it, and not after it was left. A frame from another site can only replace the page of the tab after a click or a key.

The page code also keeps some things from pages. They can't see what the style sheets of other sites load. All their clocks move in steps of 100 microseconds, at the same moments everywhere. Workers stand still while their page waits in the history, and end with it. Pages that the browser itself makes, such as those about errors, run no scripts from the web.

Each address and state in the history of a tab belongs to the page that made it (`session_history.rs`). When another page takes its place, also because the server now sends the browser somewhere else, the new page only gets the current entry. The others stay with the old page, which loads again when someone goes back to it. The same happens when one of the two pages is in a sandbox, even at the same address, because a sandboxed page has the address of its site but not its origin. The browser process reads that from the server's answer itself. A file of a type that the browser can't show counts as a sandboxed page as well. Besides that, both the browser process and the page code only take an address from the history if it has the origin of the page.

Known limits:

- The `http` and `https` pages of a site share a process.
- `Cross-Origin-Opener-Policy` does nothing. A page that opens another one without `noopener` can count its frames and send it messages, whatever that page asks for.
- If the type and the first bytes of an answer from another site don't show that it's private, the page's process gets it, as in Chrome. Sites can prevent that with the `Cross-Origin-Resource-Policy` header.
- A running request takes up to seven open files, and one that waits takes one, in the browser process, which asks the system for 8192. At most 500 requests and WebSockets run at once. A process of a site with fewer than 20 of either can start more until there are 1000, but not one of a sandboxed frame, a file or a page without a site. So many hostile sites together can keep others from loading. A process can have at most 100 WebSockets. At most 1000 more requests wait for their turn, but each process of a site can always have 100 of them. Others fail. If the files run out anyway, most things that a page asks for only fail, but text may stop loading fonts on all sites until the browser restarts.
- When a server asks for a sandbox itself, with a `Content-Security-Policy` header, the page still runs in the normal process of its site. The browser process chooses the process before that answer arrives. A sandbox like that ends with its page. In a frame from another site, it goes on if the page was replaced by the result of a `javascript:` address.
- If a page in a frame from another site moves itself to a `data:` address, the rules of the page around the frame count there too, which is stricter than in Chrome. The new page can show `data:` pages in its own frames, even if the rules of the one before it forbid that. If a page opens the `blob:` address of another page in a sandboxed frame, its own rules count, and not those of the page that made it.
- When a form has led to another site, the rules of its page about forms don't count for further redirects from there.
- When someone goes back to a frame that has to load again, the referrer rules of its `iframe` element aren't applied again. The normal rules are.
- A request from a style sheet of another site doesn't say where it comes from (`Referer`).
- Only the first 1,024 bytes of an address count when the browser decides whether it's for an ad. A website can also show ads from its own server in ways that no list knows, and it can find out that they are hidden.
- What a page preloads is loaded a second time when the page uses it.
- While a page waits for a script, the scripts and style sheets after it already load, but not what comes after a drawing or after a rule in the page itself, such as a `meta` element with a policy. Each page can have 100 of these early loads. Servers that don't allow storing an answer are asked twice.
- A site keeps at most 1000 states for the back and forward buttons. After that the oldest ones are lost. There's no limit for all sites together.
- When a page changes its own address to one of more than 64 KB, the history doesn't get that change. Loading a page from a longer address works.
- A page that is loaded again when someone goes back to it doesn't get the state that it had saved for that address.
- When someone leaves a page that is still arriving, scripts that arrive after that don't run, also not when they come back.
- Service workers don't work, even with their preference on. The checkpoint doesn't cover them yet, so it refuses them.
- A page that nests more than 500 effects, 2000 scrolling or moving parts or 1000 clips isn't drawn, or keeps its last picture. The browser can't draw much deeper safely.
- The images and web fonts of all pages have one limit, which depends on the memory of the computer. One half is for whoever comes first. The other half is divided between the tabs, and in each tab between its page and the frames that it shows. An image beyond that isn't drawn, and a web font isn't used. If a canvas gets too large for its part, its place stays empty. An image that had no room isn't asked for again when there is some.
- The browser keeps display lists of up to a quarter of that limit for each process. A page beyond it isn't drawn, or keeps its last picture. If the pages in the history of a tab have half of that, or if they left no room for a page, they are given up when the tab loads something, and load again when someone goes back to them. So a page that wasn't drawn because of them needs to be loaded again.
- If a page is too busy to handle Ctrl+V within five seconds, nothing is pasted.
- A hacked page can keep its process running for five seconds after its tab is closed, with the access it already had.
- The `blob:` addresses of a process can lead to 512 MB together, and those of all processes to 2 GB. A new address beyond that leads nowhere, and loading it fails.
- If more than about 96 MB from a process wait for message ports that are on their way to other pages, its messages to the ports that have waited longest are lost, or the new message if that isn't enough. The page isn't told. Broadcasts and storage events that wait to be copied have the same limit, and 512 MB for all processes together. New ones beyond that are lost.
- If a page closes before it has returned the messages of a port that it sent on, these messages are lost. The port still works.
- The open pages of a process can have 100,000 message ports together, counting the ones that they never close. After that, a new port only works inside the page that made it. From 50,000 on, a message that brings ports from another site is lost entirely, so that other sites can't use up all of them.
- In each process, 500 pages and workers can use message ports, and 500 can use broadcast channels, each with up to about 100 KB of names, where every name counts for 100 bytes more. What goes beyond that only works inside the page. `requestAnimationFrame` works in 500 workers of a process, and does nothing in others.
- A hacked page that sent a message port on can still send messages through it, but not read any. The browser process can't tell them from messages that an honest page sent just before it gave the port away, and that arrive late.
- After a redirect to another site, a page's rules about what its frames may load are only checked for the site, not for the full address.

## Tests

`cargo test` runs a list of escape attempts once inside the sandbox and once outside it, to show that each attempt really works when nothing stops it. `tests/checkpoint.rs` sends the checkpoint what a hacked page could send. `tests/channels.rs` sends messages that aren't valid, and starts a second process that doesn't read its messages. `tests/requests.rs` gives the network code requests that say something wrong about their length, uploads and messages that are cancelled or that nobody reads, addresses with a password, and answers that try to stop it, to fill it or to get into the wrong part of the web cache. `tests/login_pages.rs` opens pages with fields for logins, to see that only the page that the person saw gets a login, and only while nobody can read the password there. `tests/broker.rs` hands the broker on Windows what an honest process wouldn't. `cargo test --test page -- --ignored` opens a browser window and checks that a page and a frame still work after redirects to other sites, that they can send each other message ports and data, also when a port moves on before it has arrived or its last page ends too early, that closed pages leave no ports behind, that large broadcasts and storage events don't hold up other sites, that scripts for another page only run if it has the same origin, that sandboxed frames, forms, quick navigations, the history and canvases work, that a page never gets the address or the history of another one, that going back and forward leads to the right pages, that a page in the history leaves the others alone, that only the page or frame that crashes is replaced, that a site gets nothing from the web cache of another but still uses its own, that answers to requests with and without cookies are kept apart, that cookies don't follow a redirect to another site, that copies of a request are sent with their whole body, and that a cancelled upload doesn't look complete. On Linux, where it needs Xvfb, it also stops the process of a frame, to see that the browser goes on and replaces the frame, reads the window title while pages change it, types into pages, checks that all pages move at the same pace, that a covered window stands still and that the next page doesn't wait for old pictures, closes the window while a page fills the history, checks that a busy process ends after its last page is closed, that the ports of ended processes take no memory or files, and checks what page processes get from the browser and that they end with it.
