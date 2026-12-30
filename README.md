# RustyBrowser

A security-focused desktop web browser for Windows, macOS and Linux, written in Rust on the [Servo](https://servo.org/) engine.

**This is an early prototype. Don't use it for anything sensitive.** Web pages run in a sandbox, but [some gaps are left](docs/sandbox-plan.md).

## What works

- One window showing one page, with mouse, scrolling and keyboard input
- Reload (F5 or Ctrl+R, Cmd+R on macOS), back and forward (Alt+Left, Alt+Right)
- The window title always shows which site you are on
- When a page crashes, only that page, or the frame in it, is replaced with a message and a reload button

There is no address bar, tabs, downloads or settings yet.

## Security defaults

- Each site runs in its own process, separate from the one that owns the window and the network.
- Those processes are sandboxed: they can't read your personal files, start programs, connect to other apps or open network connections themselves. What a page needs from the web, the browser's own process loads for it, after checking each request.
- The browser refuses when a site's process asks for the cookies, storage or pages of another site.
- Pages can't open local files. Only a file you name on the command line can open, and it can't load others, not even pictures from the same folder.
- Requests for the camera, microphone, location, notifications and similar are refused.
- Pop-up windows don't open.
- Cookies and site data are kept only until you close the browser, and the web cache is never written to disk.
- Page processes end with the browser, even if it crashes.

## Build and run

Install Rust 1.89 or later with [rustup](https://rustup.rs/), then the tools for your system:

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

## License

[MPL-2.0](https://www.mozilla.org/MPL/2.0/), the same as Servo.
