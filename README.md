# RustyBrowser

A security-focused desktop web browser for Windows, macOS and Linux, written in Rust on the [Servo](https://servo.org/) engine.

**This is an early prototype. Don't use it for anything sensitive.** Web pages run in a sandbox, but [some gaps are left](docs/sandbox-plan.md).

## What works

- Tabs, and pages with mouse, scrolling and keyboard input
- An address bar that always shows which site you are on, and warns if the connection isn't secure. A green lock stands for normal encryption, and a blue one for post-quantum encryption. Click it to read what that means. Words that aren't an address are searched for with DuckDuckGo.
- Drop-down lists, calendars for date fields, messages from pages, colour choosers, file uploads and server sign-ins
- Files that you drag into a page. What the page has no use for opens in a new tab
- History and bookmarks, which also show up below the address while you type. The browser remembers a page for 90 days, or until you remove it from the list. Bookmarks from another browser can be imported: export them there as an HTML file, then open the list of bookmarks. All that came from files can be removed together there. Bookmarks can be in folders, and have a bar below the address if you want: press Ctrl+Shift+B, or switch it on in the settings. The right mouse button on a folder there renames or removes it.
- New tabs show the websites that you open most, and your bookmarks. The browser draws this itself, and no website hears of it. The cross on a website removes it from there, and the settings switch that part off. The arrow down leads from the empty address to the first one.
- Several windows. The menu of a link can open it in a new one, and the menu of a tab can move the tab there, where its page loads again. After a restart, all windows come back. The first one is as large as the last one was, and on Windows and macOS it's in the same place.
- Private windows, which forget the pages, cookies and sign-ins once they close. They start without those of your other windows, and have no saved passwords, passkeys or bookmarks. Downloaded files stay, and what you copy stays in the clipboard. Websites and your network can still see what you do.
- Finding words in a page, and opening closed tabs again, also those from the last time the browser was open
- Words in English that are written wrong get a red line while you type. A right click on one shows suggestions, and can add it to your dictionary. Your text stays in the page. The settings switch it off
- Downloads, with a list of them behind a button next to the address bar
- Searching the open tabs, and muting a tab: click the speaker on it, or use its menu. Tabs that opened each other can only be muted together.
- Notifications and your location, for websites that you allow it. The settings show what you have answered. Notifications come through your system while a page of the website is open. On macOS, the browser's window shows them, and websites can't ask for the location yet.
- The camera and the microphone, for websites that you allow it: until you leave the page, or from then on. The tab shows a sign while a website watches or listens, and a click on it turns them off. Nobody has tried it with a real camera so far.
- Video calls on websites, with VP8 and Opus. They are always encrypted, also against quantum computers if the other side knows how. What the other side says isn't sent back to them as an echo. Calls don't work yet in networks that only let websites through, and nobody has tried them with other browsers so far.
- Recordings that websites make of the camera, the microphone or their own sound, as WebM files with VP8 and Opus
- Warnings about websites that may be dangerous, from Google Safe Browsing, if the browser was built with a key for it. The settings switch them off. [How they work](docs/dangers.md)
- Deleting what a website has stored, or what all have, in the settings
- Links from other programs, which open in the window that you used last. On Windows and Linux, the settings have a button that makes RustyBrowser your default browser. Not on macOS yet.
- PDFs, also password-protected ones and ones with forms to fill in, shown by [PDF.js](https://github.com/mozilla/pdf.js)
- Printing pages and PDFs, in the system's own window for it, and saving pages as PDFs with text that can be selected
- A menu on the right mouse button, links that open in new tabs, full screen, and a zoom that stays for each website
- Ads and trackers are blocked on every site, with the lists of [EasyList](https://easylist.to/). Click the shield in the address bar to see how many, or to turn it off for a site if something is missing there.
- Video and sound, also in pages that add the data piece by piece, and sound that pages make themselves. A site can only make sounds after you used it. For MP4 videos, the browser uses the decoder of Windows or macOS. On Linux, it downloads Cisco's OpenH264 the first time that a page needs it, under [Cisco's license](media/openh264-license.txt). You can turn that off in the settings.
- [Staying signed in](#staying-signed-in) after you close the browser, with the vault
- [Automatic updates](docs/updates.md) for releases. There is no release yet.
- When a page crashes, only that page, or the frame in it, is replaced with a message and a reload button

| Keys (Cmd instead of Ctrl on macOS, except with Tab and Page Up or Down) | |
| --- | --- |
| Ctrl+T, Ctrl+W | Open and close a tab |
| Ctrl+Shift+T | Open the last closed tab or window again, or the tabs from the last time |
| Ctrl+N | Open a window. From a private window, it's private too, and they share what they know |
| Ctrl+Shift+N | Open a private window |
| Ctrl+Shift+A | Search the open tabs of all windows |
| Ctrl+Tab, Ctrl+Shift+Tab, or Ctrl+Page Down, Ctrl+Page Up | Next and previous tab |
| Ctrl+Shift+Page Up, Ctrl+Shift+Page Down | Move the tab. The mouse can drag it too |
| Right click on a tab | Pin it, open it twice, put it in a group, or close the others |
| Click on the name of a group | Hide its tabs, or show them again. A right click changes its name and color |
| Ctrl+1 to Ctrl+8, Ctrl+9 | Go to that tab, or to the last one |
| Ctrl+L or F6 | Type an address |
| Ctrl+R or F5 | Reload |
| Ctrl+Shift+R or Ctrl+F5 | Reload everything, without what's kept from before |
| Escape | Stop loading, close a list, leave a page's full screen or stop printing |
| Ctrl+Plus, Ctrl+Minus, Ctrl+0, or Ctrl and the mouse wheel | Zoom |
| Ctrl+J | List of downloads |
| Ctrl+F, then Enter, or F3 | Find words in the page, and go to the next place |
| Ctrl+H (Cmd+Y on macOS) | History |
| Ctrl+D | Bookmark the page, or change its bookmark |
| Ctrl+Shift+O | Bookmarks |
| Ctrl+Shift+B | Show or hide the bookmark bar |
| Ctrl+Comma | Settings |
| Ctrl+Shift+V | Paste the text without its links, bold letters and so on |
| Ctrl+S | Save the page with its pictures in one file, or the PDF |
| Ctrl+P | Print the page or the PDF |
| Ctrl+U | Show the source of the page, as the server sends it when it's asked again |
| F9 | Show only the article of the page, without all that is around it, or the whole page again |
| F11 | Full screen. On Windows and Linux, the tabs and the address come when the mouse is at the top edge |
| Ctrl+click or middle click on a link | Open it in a new tab |
| Alt+Left, Alt+Right | Back and forward |
| Ctrl+Shift+L | Show the vault's window |

The settings have the colors, the size of pages, the search engine, what comes back at the start, whether the history is kept, and the websites that can show ads. Words that you give RustyBrowser when it starts, as in `rustybrowser "some words"`, always go to DuckDuckGo. `rustybrowser --private` opens a private window.

## Security defaults

- Each site runs in its own process, separate from the one that owns the window and the network.
- Those processes are sandboxed: they can't read your personal files, start programs, connect to other apps or open network connections themselves. What a page needs from the web, the browser's own process loads for it, after checking each request.
- The browser refuses when a site's process asks for the cookies, storage or pages of another site.
- A request that another site starts brings only the cookies that your website meant for that (`SameSite`).
- Pages can't open local files. Only a file whose address you type, or name on the command line, can open, and it can't load others, not even pictures from the same folder.
- A website can only show notifications, learn your location, see you or hear you after you have allowed it, and only if its connection is secure. It can ask after you click or press a key in the page, and a page from another website inside of it can't. Private windows start without your answers, and have no notifications. All other requests are refused.
- Before a page opens in a tab or a frame, its address is compared with Google's lists of dangerous websites on your computer. Only when it seems to be in one, Google gets a short piece of a code for it, never the address.
- A page can only open a tab, a list, a calendar or the window for files after you click or press a key in it, and one thing each time.
- Files only go to your Downloads folder. A page can save one after you click in it, and has to ask for more. Programs and other files that can do harm always need a yes, and Windows and macOS are told that they're from the web.
- PDFs open in a page of the browser's own, which can't reach the website that they are from.
- A page can't upload a folder before you have said yes to the folder's name.
- Messages, sign-ins and full screen always show which site they are from, and a page that keeps showing messages can be told to stop.
- Connections use post-quantum encryption (ML-KEM together with an older method) with every website that supports it, so that nobody can record them now and read them with a quantum computer later. Websites still prove who they are with older signatures.
- Only the browser itself draws the tabs and the address, and what you type there never reaches a page.
- Cookies and site data are kept only until you close the browser, and the web cache is never written to disk. Only the vault keeps sign-ins longer, encrypted.
- The history, the bookmarks, the settings and the addresses of your tabs are encrypted (AES-256) with a key that the system keeps for your account, so a copied disk or backup reveals nothing. Programs that run as you can still read them. On Linux this needs a keyring, such as the one of GNOME or KDE. Without one, nothing is kept. If the files can't be written, for example because the disk is full, RustyBrowser says so and keeps trying. If the settings are damaged, RustyBrowser asks whether to keep a history, and keeps none until you answer.
- Page processes end with the browser, even if it crashes.

## Build and run

Install Rust 1.95 or later with [rustup](https://rustup.rs/), then the tools for your system:

| System | Also needed |
| --- | --- |
| Windows | Visual Studio Build Tools with the C++ workload and a Windows SDK, LLVM (for `libclang`), and [NASM](https://nasm.us/) in the `PATH` |
| macOS | Xcode command line tools, and NASM on Intel Macs |
| Ubuntu | The packages listed in [the build workflow](.github/workflows/build.yml) |

```
cargo run -- https://example.com
```

The build downloads the JavaScript engine already compiled from [servo/mozjs](https://github.com/servo/mozjs). To have it checked first, sign in to the [GitHub command line tool](https://cli.github.com/) and set `MOZJS_ATTESTATION=strict`. To compile it yourself instead, set `MOZJS_FROM_SOURCE=1`.

On Linux, the browser opens fonts with the FreeType library of your system, so keep your system up to date.

The first build compiles the whole engine, so expect it to take a while and use several gigabytes of disk space. Keep the output out of synced folders such as OneDrive by setting `CARGO_TARGET_DIR` to a folder elsewhere.

## Staying signed in

The vault is a second program that keeps your sign-ins and logins while the browser is closed. **It isn't ready for real passwords or sign-ins yet**: people outside the project still have to review it. The browser starts it by itself if it's in the same folder, and works without it too. This builds it there:

```
cargo build --manifest-path vault/Cargo.toml --target-dir target
```

If you have set `CARGO_TARGET_DIR`, leave out `--target-dir target`, so that both programs land in the same folder.

The key at the right end of the bar shows its window, where you make a vault first. The bar also has a button to fill in a saved login, and one to save a new one. Where you sign up, the vault can make up a password. Websites can also make passkeys and sign you in with them. [How people stay signed in](docs/sign-ins.md), [how logins are filled in](docs/logins.md), [how passkeys work](docs/passkeys.md) and [what the vault protects against](vault/docs/vault.md) have more.

## License

[MPL-2.0](https://www.mozilla.org/MPL/2.0/), the same as Servo. The licenses of all other code in the programs are in `licenses.txt`, in the folder that you download. The filter lists in `lists` are by [The EasyList authors](https://easylist.to/), under the [CC BY-SA 3.0](https://creativecommons.org/licenses/by-sa/3.0/). [More about them](lists/README.md).
