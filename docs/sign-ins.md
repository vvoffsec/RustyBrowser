# Staying signed in

The browser never writes cookies to the disk. It gives them to [the vault](../vault/docs/vault.md), a separate program that encrypts them. The vault **isn't ready for real passwords or sign-ins yet**.

## What you see

- The first time after each start that you open a website where you were signed in, the vault asks for the master password. Then all sign-ins stay open until the browser closes. It only asks if you chose the page yourself: with the address bar, by loading it again, or with a click or the Enter key in another page. If a page leads the tab there by itself, if a link goes through two other websites or more, or if you used the space bar or went back or forward, the website doesn't know you until the next page that you choose there.
- If you sign in to a website before that, the vault asks a few seconds later, to keep the new sign-in. This also needs a page that you chose there, but signing in usually opens one.
- If you say no, pages work without the saved sign-ins, new ones are lost when the browser closes, and nobody asks again until the next start. You can still unlock the vault in its own window. Then a website gets its saved sign-in with the next page that you open there. That replaces everything the website has stored in cookies until then, also if you have signed in again meanwhile, even to another account. If nothing was saved for the website, a sign-in that is new since the no is saved from that page on.
- A website inside the page of another one, such as a frame or a picture, doesn't get its saved sign-in until its own address was opened in the tab. Usually you do that. But a page can also lead the tab there for a moment, such as with a link to a download, and stay open itself. While the sign-ins are open, a tracker can recognize you again that way, but pages can only do this for a limited number of websites in five minutes. If a page has used that up, a website that you open with a link may not know you for up to five minutes, unless you type its address. While they are locked, a page can do this only once for each of your clicks, and then the vault may ask about a website that you don't see. If it asks, the page can tell that you have a saved sign-in there. So say no if you don't know why it asks about a website.
- "Delete the data" in the settings, or below the lock in the address bar, removes the saved sign-in too, with all cookies and everything else that the website has stored. If the saved sign-ins are locked, the vault asks for the master password first to remove a single one. Removing all of them asks for nothing.
- Signing out in the page of the website itself removes the saved sign-in. Signing out only inside the page of another one doesn't, if you haven't opened the website itself since the start of the browser.

Of each registrable domain, such as `example.com`, all cookies with an expiry date are kept, but only if one of them is hidden from scripts (`HttpOnly`), as sign-ins usually are. Otherwise nearly every website would need the master password. Nothing is kept for a server that is opened by its number, such as `192.168.1.1`: a page could make up endless ones to fill the vault.

Somebody who can change the vault's files can put back an older copy of the saved sign-ins. Then one that you have removed is there again, if the website still accepts it. They can't read it.

A saved sign-in also replaces a cookie that somebody in the same network has slipped in before, over a connection without encryption. But if a page of the website was loaded before its saved sign-in came back, such as in a frame, its scripts can still add cookies.

## How the two programs belong together

- The browser starts `rustybrowser-vault` right after its own start, on another thread, and only from the folder with its own program. If the vault is missing, doesn't start or ends early, the log says so, and cookies are kept until the browser closes, as without a vault.
- They talk over a connection without a name that another program could open, one request at a time. While the vault asks about the sign-in of a page, the pages of other websites that you open for the first time wait too, unless another page leads there. Nothing waits for the question about a new sign-in: a website that you open meanwhile doesn't know you until its next page.
- Only one browser at a time has the vault. If you start a second one, its first page waits up to six seconds, and then it works without saved sign-ins.
- Changed sign-ins are saved every five seconds and when the browser closes, which takes two seconds longer at most. If that doesn't work, such as while the sign-ins are locked, changes wait for another minute. If they are still locked when the browser closes, they are lost, because nobody asks then. That also happens to a new sign-in of the last five seconds. A question of the vault that is still open ends as if you had said no, so that it holds up nothing. Only Windows Hello and Touch ID can't be closed that way, and changes since they opened may be lost.
- `src/vault.rs` is the browser's side. `vendor/servo-net/sign_ins.rs` decides which cookies are kept, and has pages wait for them. Saved cookies follow the same rules as new ones.

The vault has to be installed in a certain way, or other programs can read its memory: see [Installing it](../vault/docs/vault.md#installing-it).

`tests/sign_ins.rs` runs both programs, and says how.
