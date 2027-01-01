# Warnings about dangerous websites

RustyBrowser can warn about websites that try to steal passwords or spread harmful programs. It uses [Google Safe Browsing](https://safebrowsing.google.com/), which is free for programs that nobody earns money with.

Google works to provide the most accurate and up-to-date information about unsafe web resources. However, Google cannot guarantee that its information is comprehensive and error-free: some risky sites may not be identified, and some safe sites may be identified in error.

## What you see

- Instead of the page, the browser shows a question that says what Google suspects. "Go back" leads to the page before, or to an empty tab. "Open anyway" opens the website, and the browser doesn't warn about that server again until it closes.
- The settings have a switch for the warnings.

## What Google learns

- The browser gets lists from Google, about every half an hour. They don't have addresses in them, only the first 4 bytes of a hash (SHA-256) for each. The comparison happens on your computer.
- If something in the address of a page or a frame has a hash that begins like one in the lists, the browser sends those 4 bytes to Google and gets all the full hashes that begin like that. Many addresses share the same 4 bytes. This also happens for less than one in a hundred harmless addresses.
- Google never gets the address, a cookie or anything else about you, but it sees the address of your network, as every server does. This also goes for private windows.
- The answers are kept in memory for as long as Google says, at most a day. The lists are kept in the folder `Dangers` of the browser's data. They are the same for everybody.

## Limits

- If Google doesn't answer within 3 seconds, the page opens. Right after a start, each page and each redirect also waits up to 3 seconds for the settings and the lists on your disk. If your system asks you for the key first and that takes longer, the page opens without a check.
- Only pages that open in a tab or a frame and files that are saved are looked up, also after each redirect, but not pictures or scripts. Only the page of a tab brings up the warning. A frame shows an error instead. A dangerous file isn't saved, and nobody asks whether you want it anyway.
- Until the lists have come for the first time, there are no warnings.
- Google counts the requests of all browsers with the same key together. If there are too many, it stops to answer, and the lists get old. A website could cause that on purpose.

## The key

Google wants to know which program asks, so whoever builds the browser needs a key. Without one, the browser warns about nothing, and the settings don't show the switch. It's read while the browser is built:

```
SAFE_BROWSING_KEY=... cargo build --release
```

The releases get it from the secret `SAFE_BROWSING_KEY` of the repository. Everybody can find the key in the finished program. So limit it to the Safe Browsing API, and don't use its project for anything else.

## How the parts belong together

- `src/dangers.rs` gets the lists, looks up pages and asks Google. `src/dangers/lists.rs` reads and keeps the lists, and `src/dangers/addresses.rs` makes the names that are looked up from an address.
- `vendor/servo-net/blocker.rs` asks before each page, and `src/app.rs` shows the question.
- On GitHub, one test gets Google's real lists and looks up the pages that Google has for such tests. It needs the key: `SAFE_BROWSING_KEY=... cargo test --bin rustybrowser google_warns_about -- --ignored --nocapture`.
