# The vault

A separate program that keeps RustyBrowser's passwords, passkeys and saved sign-ins. The browser starts it and gets one item at a time, only after the person has unlocked the vault.

It is **not ready for real passwords**. It has no window yet, so a normal build can't be unlocked at all, and nothing in the browser uses it. It still needs a review by people outside the project.

## What it protects against

| Who is attacking | What stops them | What remains possible |
| --- | --- | --- |
| Someone with a copy of the vault file | Encryption, the master password and the device secret | Guessing a weak password, if they have the device secret too |
| Someone with a copy of a backup | A random 256-bit recovery code | Nothing practical, unless they find the code |
| A hacked web page | The browser's sandbox, and the browser naming the site itself | Reading a password that is filled into that same page |
| A hacked browser process | The vault asks the person, and limits how many logins it gives out | Getting some logins one by one while the vault is open, and all open sign-ins. It can also [find out](#what-a-hacked-browser-can-find-out) which websites the person uses |
| A program that runs as the same person | `harden` closes the vault's memory to it, if the vault is [installed right](#installing-it) | Recording keys, imitating our windows, changing how the browser starts, reading the files |
| Malware with administrator rights | Nothing reliable | Everything that is unlocked while it runs |

### What a hacked browser can find out

A browser has to ask whether there is something for a website, so a hacked one can try names from a list. The vault counts the websites, whatever is asked about them:

- **Logins and passkeys**: 30 websites in 5 minutes, and only while the vault is open. For more, the person has to type the master password.
- **Sign-ins**: 300 websites in 5 minutes, also while the vault is locked, because the browser has to know whether unlocking is worth it. That's enough to open all tabs of last time. For more, the person has to type the master password.
- After 10 refusals in 15 minutes, everything is paused and the answer is the same for every website, until some of that time has passed or the person types the password.

This makes a search slow and visible, but doesn't prevent it. The counts are only in memory, so a browser that is completely taken over can start the vault again and go on with 300 more websites. So don't count on the vault to hide where the person is signed in. Once the sign-ins are open, such a browser can also change or remove them, and find out from that which ones there are.

One website, with all its subdomains, can save at most 200 sign-ins and 2 MB, of 10,000 and 64 MB for all. Somebody with many domains can still fill the space.

### New passwords

A saved password is replaced only in a login for exactly the same host. On another host of the website, the vault makes a second login, so that a page on `blog.example.com` can't destroy the password of `example.com`. The question names the login, its address and every other website that gets the new password too. If there are more than 5, or one of them is without https, the vault makes a new login instead.

## Keys

- The **unlock key** needs the master password (Argon2id, at least 256 MiB and 3 passes) and the device secret, 32 random bytes that stay on the computer.
- It encrypts the random **root key**. From that come the key for passwords and passkeys, and the one for sign-ins, so an open sign-in key can't open passwords.
- Every item has its own random key. An encrypted list has the hash of each item, so swapped, removed or older items are noticed. The list also belongs to one start of the file, which is new with each master password, so parts of files from before and after a new password never fit together.
- The **backup key** comes from the recovery code of 24 words. The master password never opens a backup.
- A new recovery code always comes with a new master password and a new root key. Otherwise an older vault file would bring back the old code, and still open with the password that the person types.
- Encryption is AES-256-GCM-SIV. All of this is symmetric and safe from quantum computers as far as anyone knows, except that Windows computers seal the device secret with RSA in the security chip. That is why the device secret is never the only protection.

## Older files

Someone who can write to the vault's folder can replace the complete vault file with an older copy. The vault can't tell, so this remains possible:

- **From after the last new password**: the older file opens. Newer passwords and passkeys are missing, and changed ones have their old values. The recovery code is the same one. The next backup has the older contents too, and as with every backup, it pushes out older ones in time.
- **From before the last new password**: it opens only with the password from then, so the person's password is refused. If they type the older one anyway, or if they went back to a password that they had before, that vault is in force again, with the recovery code from then. So never use an old master password again. The vault reports backups whose names say that they are newer than the vault and whose code it doesn't know, but someone who can write to the folder can also delete or rename those.

## Backups

- The names of backups are only hints for the person. Number and time are encrypted inside, and only those that the vault's own key opens are counted, compared or removed. Empty, damaged or foreign files, copies and renamed backups change nothing.
- Backups that don't open are never removed just to make room. A new recovery code removes all that an old code of this vault opens, whatever their names are.
- After a vault was restored, all backups from before stay until the person confirms that nothing is missing. The restore names those that have something the restored vault lacks, whatever their dates say.

## Installing it

A program that opens the vault in its first moments, before it can protect itself, keeps that access. How to prevent this depends on the system:

- **Linux**: install the vault so that people can run it but not read it: owned by root, with mode 0711. `tests/memory.rs` tries both kinds of installation at each of these moments:

  | When | Mode 0711, owned by root | An ordinary mode such as 0755 |
  | --- | --- | --- |
  | The new process is still a copy of the browser | Closed by `launch` | Closed by `launch` |
  | The vault's program has started | Closed by the kernel | **Open**, and nothing warns about it |
  | `harden` has run, before the vault opens any of its files | Closed | Closed, but who came in before keeps access to the memory |

  A debugger could stay from one moment to the next, even with mode 0711. So the vault doesn't start while the browser is being debugged, or if it finds a debugger in its own process. Someone who controls the browser can still get around this, as they decide what it starts. An administrator who sets `fs.suid_dumpable` to 1 also opens mode 0711.
- **macOS**: sign it with the Hardened Runtime, or `task_for_pid` stays possible. A release build doesn't start without it, and a debug build only complains. No paid certificate is needed: `codesign --force --sign - --options runtime rustybrowser-vault`, as the last step of the build. Never add the entitlement `get-task-allow`. As on Linux, the vault doesn't start while the browser is being debugged. Nobody has tried this part on a Mac yet.
- **Windows**: nothing to do. The browser starts the vault with access lists that are closed already.

The keys are locked in memory, which keeps them out of the swap file. If the system doesn't let the vault lock enough, it raises its own limit as far as it may, and then goes on without. `harden::keys_may_be_swapped` tells whether that has happened. Other secrets, such as a password that is being filled in, are in ordinary memory, which is wiped after use but could be swapped out before that.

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

- The window: unlocking, setup, the list, import and export. It has to say so when a password is weak, when a backup failed, when `harden::keys_may_be_swapped` is true, and what `setup::Notices` and `setup::Restored` report. It must not take a click for the last question as an answer to the next one: see `Surroundings` in `session.rs`.
- Deleting an item for good. It must also remove the item from older backups, where it stays for now.
- Windows Hello and Touch ID. They must release a key, not only answer yes or no. Until then the vault asks for the master password after 15 minutes, and for each passkey.
- Locking when the computer locks or sleeps. For now it notices sleep once it wakes up.
- The device secret in a security chip on Linux and macOS. There it's a file that only the person can read, so malware that copies files can take it too, and the master password carries the protection.
- Protecting the browser process, which has the sign-ins that are in use and the connection to the vault. Until then, a program of the same person that gets into it can do what a hacked browser process can. The browser can't use everything in `harden`, because JavaScript and graphics drivers need some of what that turns off. Once it's protected, `launch::check_parent` needs another way to find the browser's program on Linux.
- Signed builds, so that the vault can check who started it. For now, `launch::check_parent` only looks whether that program is in the same folder, which stops mistakes and not attackers.

## Tests

`cargo test` runs everything except the attacks on the real program, which need a build that types the password by itself:

    cargo test --features test-prompts --test attacks
