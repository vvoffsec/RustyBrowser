# The vault

A separate program that keeps RustyBrowser's passwords, passkeys and saved sign-ins. The browser starts it and gets one item at a time, only after the person has unlocked the vault.

It is **not ready for real passwords**. It has no window yet, so a normal build can't be unlocked at all, and nothing in the browser uses it. It still needs a review by people outside the project.

## What it protects against

| Who is attacking | What stops them | What remains possible |
| --- | --- | --- |
| Someone with a copy of the vault file | Encryption, the master password and the device secret | Guessing a weak password, if they have the device secret too |
| Someone with a copy of a backup | A random 256-bit recovery code | Nothing practical, unless they find the code |
| A hacked web page | The browser's sandbox, and the browser naming the site itself | Reading a password that is filled into that same page |
| A hacked browser process | The vault asks the person, and limits how many logins it gives out | Getting some logins one by one while the vault is open, and all open sign-ins |
| A program that runs as the same person | `harden` closes the vault's memory to it, if the vault is [installed right](#installing-it) | Recording keys, imitating our windows, changing how the browser starts, reading the files |
| Malware with administrator rights | Nothing reliable | Everything that is unlocked while it runs |

## Keys

- The **unlock key** needs the master password (Argon2id, at least 256 MiB and 3 passes) and the device secret, 32 random bytes that stay on the computer.
- It encrypts the random **root key**. From that come the key for passwords and passkeys, and the one for sign-ins, so an open sign-in key can't open passwords.
- Every item has its own random key. An encrypted list has the hash of each item, so swapped, removed or older items are noticed. Someone who can replace the complete file with an older copy isn't noticed.
- The **backup key** comes from the recovery code of 24 words. The master password never opens a backup.
- Encryption is AES-256-GCM-SIV. All of this is symmetric and safe from quantum computers as far as anyone knows, except that Windows computers seal the device secret with RSA in the security chip. That is why the device secret is never the only protection.

## Installing it

A program that opens the vault in its first moments, before it can protect itself, keeps that access. How to prevent this depends on the system:

- **Linux**: install the vault so that people can run it but not read it: owned by root, with mode 0711. The kernel then closes it from the start. With an ordinary mode such as 0755 the gap stays open, and nothing warns about it. `tests/memory.rs` checks that this works.
- **macOS**: sign it with the Hardened Runtime, or `task_for_pid` stays possible. A release build doesn't start without it, and a debug build only complains. No paid certificate is needed: `codesign --force --sign - --options runtime rustybrowser-vault`, as the last step of the build. Never add the entitlement `get-task-allow`.
- **Windows**: nothing to do. The browser starts the vault with access lists that are closed already.

A computer that hibernates writes all of its memory to the disk, and the keys of an open vault with it. Only an encrypted disk protects them then.

## Where the code is

| File | What it does |
| --- | --- |
| `main.rs`, `session.rs`, `protocol.rs` | Starting, deciding about each request, and the list of possible requests |
| `setup.rs` | New vault, new password, recovery |
| `store.rs`, `sign_ins.rs` | The two files |
| `recovery.rs`, `backup.rs` | The recovery code and automatic backups |
| `transfer/` | CSV import and export, and encrypted files for another RustyBrowser |
| `sites.rs` | Which logins and passkeys fit a page |
| `passkeys.rs` | Making passkeys and signing: ML-DSA if the site accepts it, otherwise ES256 |
| `harden/` | Memory that others can't read, on each system |
| `launch/`, `device/` | The private connection, and the device secret |
| `crypto.rs`, `secret.rs`, `files.rs` | What all of these use |

## Still missing

- The window: unlocking, setup, the list, import and export. It has to say so when a password is weak.
- Windows Hello and Touch ID. They must release a key, not only answer yes or no. Until then the vault asks for the master password after 15 minutes, and for each passkey.
- Locking when the computer locks or sleeps. For now it notices sleep once it wakes up.
- The device secret in a security chip on Linux and macOS. There it's a file that only the person can read, so malware that copies files can take it too, and the master password carries the protection.
- Protecting the browser process, which has the sign-ins that are in use. It can't use everything in `harden`, because JavaScript and graphics drivers need some of what that turns off. Once it's protected, `launch::check_parent` needs another way to find the browser's program on Linux.
- Signed builds, so that the vault can check who started it.

## Tests

`cargo test` runs everything except the attacks on the real program, which need a build that types the password by itself:

    cargo test --features test-prompts --test attacks
