# Staying signed in

The browser never writes cookies to the disk. It gives them to [the vault](../vault/docs/vault.md), a separate program that encrypts them. The vault **isn't ready for real passwords or sign-ins yet**.

## What you see

- The first time after each start that you open a website where you were signed in, the vault asks for the master password. Then all sign-ins stay open until the browser closes.
- If you sign in to a website before that, the vault asks a few seconds later, to keep the new sign-in.
- If you say no, pages work without the saved sign-ins, new ones are lost when the browser closes, and nobody asks again until the next start. You can still unlock the vault in its own window. Then a website gets its sign-in with the next page that you open there, also if you have signed in again meanwhile. A sign-in that is new since the no is saved from that page on.
- A website inside the page of another one, such as a frame or a picture, doesn't get its saved sign-in until its own address was opened in the tab. Usually you do that. But a page can also lead the tab there for a moment, such as with a link to a download, and stay open itself. Then the vault may ask about a website that you don't see, and a tracker can recognize you again. So say no if you don't know why it asks about a website.
- Signing out in the page of the website itself removes the saved sign-in. Signing out only inside the page of another one doesn't, if you haven't opened the website itself since the start of the browser.

Of each registrable domain, such as `example.com`, all cookies with an expiry date are kept, but only if one of them is hidden from scripts (`HttpOnly`), as sign-ins usually are. Otherwise nearly every website would need the master password. Nothing is kept for a server that is opened by its number, such as `192.168.1.1`: a page could make up endless ones to fill the vault.

If somebody in the same network slips in a cookie over a connection without encryption, a saved one that is `Secure` replaces it.

## How the two programs belong together

- The browser starts `rustybrowser-vault` right after its own start, on another thread, and only from the folder with its own program. If the vault is missing, doesn't start or ends early, the log says so, and cookies are kept until the browser closes, as without a vault.
- They talk over a connection without a name that another program could open, one request at a time. While the vault asks about the sign-in of a page, the pages of other websites that you open for the first time wait too. Nothing waits for the question about a new sign-in: a website that you open meanwhile doesn't know you until its next page.
- Only one browser at a time has the vault. If you start a second one, its first page waits up to six seconds, and then it works without saved sign-ins.
- Changed sign-ins are saved every five seconds and when the browser closes, which takes two seconds longer at most. If that doesn't work, such as while the sign-ins are locked, changes wait for another minute. If they are still locked when the browser closes, they are lost, because nobody asks then. That also happens to a new sign-in of the last five seconds.
- `src/vault.rs` is the browser's side. `vendor/servo-net/sign_ins.rs` decides which cookies are kept, and has pages wait for them. Saved cookies follow the same rules as new ones.

The vault has to be installed in a certain way, or other programs can read its memory: see [Installing it](../vault/docs/vault.md#installing-it).

`tests/sign_ins.rs` runs both programs, and says how.
