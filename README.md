# RustyBrowser

A security-focused desktop web browser for Windows, macOS and Linux, written in Rust on the [Servo](https://servo.org/) engine.

**This is an early prototype. Don't use it for anything sensitive.** Web pages run in a sandbox, but [some gaps are left](docs/sandbox-plan.md).

## What works

- Tabs, and pages with mouse, scrolling and keyboard input
- An address bar that always shows which site you are on, and warns if the connection isn't secure. A green lock stands for normal encryption, and a blue one for post-quantum encryption. Click it to read what that means. Words that aren't an address are searched for with DuckDuckGo.
- Drop-down lists, messages from pages, colour choosers, file uploads and server sign-ins
- A menu on the right mouse button, links that open in new tabs, full screen, and zoom for each tab
- Ads and trackers are blocked on every site, with the lists of [EasyList](https://easylist.to/). Click the shield in the address bar to see how many, or to turn it off for a site if something is missing there.
- [Staying signed in](#staying-signed-in) after you close the browser, with the vault
- [Automatic updates](docs/updates.md) for releases. There is no release yet.
- When a page crashes, only that page, or the frame in it, is replaced with a message and a reload button

| Keys (Cmd instead of Ctrl on macOS, except with Tab) | |
| --- | --- |
| Ctrl+T, Ctrl+W | Open and close a tab |
| Ctrl+Tab, Ctrl+Shift+Tab | Next and previous tab |
| Ctrl+1 to Ctrl+8, Ctrl+9 | Go to that tab, or to the last one |
| Ctrl+L or F6 | Type an address |
| Ctrl+R or F5 | Reload |
| Ctrl+Shift+R or Ctrl+F5 | Reload everything, without what's kept from before |
| Escape | Stop loading, close a list or leave a page's full screen |
| Ctrl+Plus, Ctrl+Minus, Ctrl+0, or Ctrl and the mouse wheel | Zoom |
| F11 | Full screen |
| Ctrl+click or middle click on a link | Open it in a new tab |
| Alt+Left, Alt+Right | Back and forward |
| Ctrl+Shift+L | Show the vault's window |

There are no downloads or settings yet.

## Security defaults

- Each site runs in its own process, separate from the one that owns the window and the network.
- Those processes are sandboxed: they can't read your personal files, start programs, connect to other apps or open network connections themselves. What a page needs from the web, the browser's own process loads for it, after checking each request.
- The browser refuses when a site's process asks for the cookies, storage or pages of another site.
- Pages can't open local files. Only a file whose address you type, or name on the command line, can open, and it can't load others, not even pictures from the same folder.
- Requests for the camera, microphone, location, notifications and similar are refused.
- A page can only open a tab, a list or the window for files after you click or press a key in it, and one thing each time.
- A page can't upload a folder before you have said yes to the folder's name.
- Messages, sign-ins and full screen always show which site they are from, and a page that keeps showing messages can be told to stop.
- Connections use post-quantum encryption (ML-KEM together with an older method) with every website that supports it, so that nobody can record them now and read them with a quantum computer later. Websites still prove who they are with older signatures.
- Only the browser itself draws the tabs and the address, and what you type there never reaches a page.
- Cookies and site data are kept only until you close the browser, and the web cache is never written to disk. Only the vault keeps sign-ins longer, encrypted.
- Page processes end with the browser, even if it crashes.

## Build and run

Install Rust 1.95 or later with [rustup](https://rustup.rs/), then the tools for your system:

| System | Also needed |
| --- | --- |
| Windows | Visual Studio Build Tools with the C++ workload and a Windows SDK, and LLVM (for `libclang`) |
| macOS | Xcode command line tools |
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

The key at the right end of the bar shows its window, where you make a vault first. The bar also has a button to fill in a saved login, and one to save a new one. [How people stay signed in](docs/sign-ins.md), [how logins are filled in](docs/logins.md) and [what the vault protects against](vault/docs/vault.md) have more.

## License

[MPL-2.0](https://www.mozilla.org/MPL/2.0/), the same as Servo. The filter lists in `lists` are by [The EasyList authors](https://easylist.to/), under the [CC BY-SA 3.0](https://creativecommons.org/licenses/by-sa/3.0/). [More about them](lists/README.md).
