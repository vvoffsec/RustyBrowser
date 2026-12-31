# Updates

The goal: a fix reaches people within hours, and nobody but us can send them a new version. Not someone who controls their network, and not someone who has taken over the GitHub account.

## For people

RustyBrowser looks for a new version ten seconds after it starts, and then every hour. It downloads, checks and installs one by itself, without administrator rights. The new version runs from the next start. Until then, the bar has a button, "Restart to update", that does this at once. The tabs come back then. If the system can't keep a key for the browser's own files (see `src/keep.rs`), they don't, and the button says "Update (closes all tabs)".

The browser asks GitHub for this. GitHub sees the address of the computer, as every website does, and nothing else about the person. It isn't told which version they have.

Only a browser from a release updates itself. One from `cargo run` doesn't.

## What is where

A release is an archive for each system. On macOS, the folder is an app, and both of these are in `Contents/MacOS`:

```
RustyBrowser/
  RustyBrowser       the start program (src/bin/start.rs)
  files/             the browser, the vault and what they need
```

On Windows, Microsoft's C++ runtime is in both folders, because not every computer has it. The workflow takes it away from GitHub's machine before it tries the release.

Newer versions go into a folder of the person: `RustyBrowser/Versions` in `%LOCALAPPDATA%`, `~/Library/Application Support` or `~/.local/share`. Each has a folder of its own, such as `0.2.0`, with the contents of `files`.

The start program starts the newest version that works. So does the browser itself if somebody opens it directly, for example because they pinned it to the taskbar. No file of a running browser is ever changed, so a power cut or a full disk in the middle of an update does no harm: the file `complete` comes last, and nothing is started without it.

A version that doesn't work must not lock people out, because then no update could help them either. So if it fails three times in a row, the start program goes back to the one before. A start has failed if the browser ended before it had looked for updates, which it does after ten seconds, and wasn't closed normally either. So a version that hangs or crashes can't keep its own fix away. It doesn't matter whether there was an answer within 30 seconds, because people can be offline. Windows opened within ten seconds count as one start, and none counts while another window of that version has run for longer. Failing counts for a version that has worked before too, because its files may be damaged. The older version then loads the failed one again: at once if that has worked before, and otherwise after a day. A version that a window uses is never replaced or removed. Once the new one has worked, older versions are removed, except for the last one that had worked too. The one that came with the download always stays.

## What is checked

Each release has a file `update` with the version, and the size and SHA-256 of each archive. It's signed twice, and the browser takes it only if both signatures are right (`src/updates/signed.rs`):

- ML-DSA-87, which a quantum computer can't forge
- Ed25519, in case somebody finds a flaw in the newer kind

Everything is checked before the archive is opened. The browser only takes a version that is newer than its own, so nobody can bring back an old one with known holes.

The connection to GitHub is encrypted, with post-quantum keys if GitHub's server offers them, but the safety of updates doesn't depend on it.

## Known limits

- Someone who controls the network or the GitHub account can keep new versions away from people, and the browser doesn't warn about that yet.
- Another program that runs as the same person can change the browser's files. That isn't new: it could do that with any program that is installed without administrator rights.
- Windows and macOS warn when people open their first download, because we have no paid certificates. Updates bring no such warning.
- The start program itself is never updated. A new download replaces it.
- Somebody may have pinned a downloaded version instead of the start program. Once that version is removed, the pin leads nowhere, and they have to open the start program again.
- If the computer is turned off three times in a row while the browser waits for the first answer about updates, or loads one, that counts as three failed starts. The older version then runs until it has loaded the newest one.
- Without a screen to draw on, no version can start, but the starts count anyway. After three, the start program uses the older version until that has loaded the newer one again.
- A release contains code from hundreds of crates. The checks below show that GitHub built it from the right commit, not that all of this code is good. If one of the crates is hacked and nobody notices, its code is in the release, with our signature.

## Making a release

The secret key is on the computer of the person who makes the releases, in a file that is encrypted with a password (Argon2id with 1 GB of memory, and AES-256), and on paper as 24 words. It's never on GitHub.

### Once, at the start

Whoever changes the program `sign-updates`, or a crate in it, gets the key. So build it only once, from a commit that you have checked, and keep the finished program beside the key. Don't build it again for each release. It's best on a computer that does nothing else.

```
cargo build --release --locked --manifest-path vault/Cargo.toml --no-default-features --features keys --bin sign-updates
```

It's in `vault/target/release` then. On a Mac, it also needs `codesign --force --sign - --options runtime sign-updates`. Then make the key:

```
sign-updates make KEY src/updates/public-key
```

`KEY` is where the secret key goes, outside of this folder. Commit the public key. While that file is empty, the browser doesn't look for updates. If the secret key is lost, `restore` instead of `make` brings it back from the 24 words. Without those, no browser that people have can ever be updated again.

### For each release

1. [Update the filter lists](../lists/README.md#how-to-update-them). Raise `version` in `Cargo.toml` and `Cargo.lock`, and bring that to `main`. Wait until all tests have passed.
2. Look at what has changed since the last release, on your own computer, and above all at both files `Cargo.lock`: `git diff v0.1.0 COMMIT`. `COMMIT` is the full name of the commit that you have looked at. Never take it from GitHub's pages or from the draft, because someone who has taken over the account decides what is there.
3. Start the workflow "Release" on `main`. It makes a draft with the archives. Each system is built by a job of its own, and another job compares the archives with the hashes from those jobs, and makes sure that all of them ran on GitHub's machines.
4. Download only these, into an empty folder: `gh release download v0.2.0 --pattern 'rustybrowser-*.tar.gz' --dir FOLDER`
5. Check that each was built from your commit, on GitHub's own machines:

   ```
   gh attestation verify FILE --repo vvoffsec/RustyBrowser --signer-workflow vvoffsec/RustyBrowser/.github/workflows/release.yml --source-ref refs/heads/main --source-digest COMMIT --deny-self-hosted-runners
   ```

6. Sign them. This asks for the password, and works out sizes and hashes from the four files in the folder:

   ```
   sign-updates sign KEY src/updates/public-key 0.2.0 FOLDER
   ```

7. Add the file and publish: `gh release upload v0.2.0 FOLDER/update`, then `gh release edit v0.2.0 --draft=false --latest`.

Publish a fix soon after its code is public, because others can read from it what was wrong.

If the key has to change, make the new one with another path for the public key. Put that public key into a release, and sign that and later ones with both keys: append the second signature to the file `update`. Older browsers take a release if any signature is from the key that they know.

## Tests

`cargo test --features test-updates --test updates` lets the real browser update itself from a server of the test, on every system. It also offers releases that are signed by somebody else, changed, damaged or older, and a new version that doesn't work.
