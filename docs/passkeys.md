# Passkeys

A passkey signs you in to a website without a password. [The vault](../vault/docs/vault.md), a separate program, makes it, keeps it encrypted and signs with it. The website only gets a signature that is good for one sign-in there. The vault **isn't ready for real passwords or sign-ins yet**, and that goes for passkeys too.

## What you see

- A website offers to make a passkey, or to sign you in with one. After your click, the vault asks in its own window, and wants your fingerprint, your face or the master password each time. If you have several passkeys for the website, you choose one there.
- If there is none, or the vault can't help, the browser says why. The website only hears of it once you have closed that.

## How it's kept safe

- A page can only ask after you have pressed a button or a key in it, once for each press, and only while you see its tab. While the vault still asks you about one passkey, all other requests are refused.
- Which website asks comes from the browser's own records, not from the page. The vault writes the text that says where the signature is for, and shows you that website. If the passkey is for a wider domain than that server, it shows that domain too. So a page that has broken out of the JavaScript engine still can't get a signature for another website.
- A page can only use passkeys of its own domain, and only over an encrypted connection or on `localhost`. The page's side, the vault and the website itself each check that.
- A frame gets no passkey if any page around it is from another server, because you can't see where a frame is from.
- A website doesn't get to know why there was no passkey. The answer is the same if you say no, if there is none, if the vault is locked or if you have no vault. The one exception is a website that names a passkey that you have and wants a new one: once you have agreed to that, it hears that there is one already.
- Until you have answered, no page gets anything from your mouse and keyboard, and their other questions wait. So a page can't tell whether the vault is asking you or the browser is saying that there is no passkey. That also goes for other tabs, and for the page that comes next. Saved sign-ins of websites that weren't open since the start don't come back until then either, because the vault can't give any out while it asks.
- If you click or type in a page while the vault asks, the browser says so and names the website. A click also brings the vault's window back to the front, and so does the button with the key. Some systems don't allow that, and only show that the window wants something.
- Every page is told that passkeys work here, whether you have a vault or not.
- New passkeys are post-quantum (ML-DSA) if the website accepts that, and ES256 otherwise.

## How the parts belong together

- `vendor/servo-script/dom/credentialmanagement` is what pages see. It runs in the process of the page.
- `vendor/servo-constellation/passkeys.rs` keeps the request until the window takes it. `page_messages.rs` checks it and adds which website it is.
- `src/passkeys.rs` is the window's side. It asks the vault on another thread, passes on the answer, and says why there is no passkey.

`tests/passkeys.rs` runs both programs on Linux, and says how.

## Known limits

- Saved passkeys aren't offered in the field for a user name. You have to click on the website's button for them. A website that asks by itself as soon as its page opens is refused, and has to offer a button.
- Keys that you carry around, such as a USB key, and passkeys on a phone don't work.
- [Private windows](../README.md#what-works) have no passkeys.
- If the website gives up or goes to another page while the vault asks you, the question stays. A passkey that you make then is in the vault, but the website doesn't know it. You can remove it in the vault's window.
- Websites on several domains that share their passkeys can only use them on the domain that they were made for.
- Pages can't get saved passwords through the same interface. The browser fills those in [another way](logins.md).
