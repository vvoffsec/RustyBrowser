# Filling in and saving logins

A login is a user name and a password for a website. [The vault](../vault/docs/vault.md), a separate program, keeps them encrypted, and the browser fills them in. The vault **isn't ready for real passwords or sign-ins yet**.

## What you see

- When you go to a field for a user name or a password, the bar at the top of the window has the button "Fill in login", beside the key of the vault. It's there for every such field, whether the vault has a login for it or not: the browser doesn't ask before you click.
- After a click, a list shows the saved logins of the website, with the site that they are for. If the vault is locked, it first asks who you are, in its own window. If you go to another tab or website meanwhile, there is no list. The last line opens the vault's window.
- The login that you pick is put into the page, and nothing is sent until you do that. If it was saved for another website of the same organization, the vault asks you about that first.
- After you have signed in somewhere, the bar has the button "Save login" for two minutes, also on the next page of that tab. After a click, the vault asks in its own window whether to save it, and says if it takes the place of an older password. A newer login takes the place of one that you haven't saved. There is no button for a login that was just filled in from the vault in the same tab.
- In a narrow window, both buttons are small pictures: a field with three dots, and an arrow that leads into a tray. If the address of the website couldn't be read beside them, they aren't there. If there's room for only one, it's the one for saving. The shield of the ad blocker can go while they are there.

If the vault refuses something, a short note says why, unless you said no yourself. A login that wasn't saved because of that can be saved for another two minutes.

## How it's kept safe

- Nothing is filled in without two clicks of yours, or keys: on the button, and on a login. A page can only make the button come and go. It can't open the list, and the browser draws both itself.
- A page doesn't get to know whether there is a vault, whether it's locked, what is in it, or why nothing was filled in. All of that only appears in the bar, in the list, in notes of the browser and in the vault's window.
- Which website asks comes from the browser's own records, not from the page. They have the site of the tab and of every frame down to the one with the field. If those aren't all of one website, there are no buttons for that frame, because you can't see where a frame is from. The vault checks that again, and decides which logins fit, once for the list and again for the login that you pick.
- A login only goes to the page that the list was opened for. If that page is gone, it goes nowhere.
- The browser never has more than one password from the vault at a time, and wipes it once the page has it. To know that login again when it's sent, it keeps two numbers made from it with a random key, which don't say what it is. They go with the tab.
- A login that you could save is only in the browser's memory. It's wiped when it's saved, when you say no to that, after two minutes, or when its tab closes. While the vault asks you about it, it stays until you answer. Until then, a page can show the button with a login that you never typed. So read what the vault asks.
- The log never has a user name, a password or a website because of this.

A page gets the password that is filled in, and so does everything that the page lets in, such as its scripts. A website that has been taken over can read it, just as if you had typed it.

## How the parts belong together

- `vendor/servo-script` finds the fields in a page, fills them in and reads what is sent. It runs in the process of the page.
- `vendor/servo-constellation/logins.rs` keeps the last field and the last login that was sent for each tab, and `page_messages.rs` adds which website it is.
- `src/logins.rs` is the window's side: what you have asked for, what there is to save, and what the list says. The buttons are in `src/bar/view.rs`.
- `src/vault.rs` talks to the vault, one request at a time. All that is about logins runs on another thread, because the vault can wait minutes for you. Only one such request runs at a time, and another click does nothing until then.
- While the vault asks because of a login, other websites don't wait for it: one that you open for the first time then doesn't know you until its next page. If the vault is still asking about [a sign-in](sign-ins.md), a click on one of the buttons counts, and its turn comes after that.
- Closing the browser doesn't wait for an open question. The answer is a no then, and sign-ins that have changed since the question came aren't saved.

`tests/logins.rs` runs both programs on Linux, and says how.

## Known limits

- The browser can't tell whether a website took a login. So it also offers to save a wrong password.
- Some websites ask for the user name on a page of its own. A login that is saved there may have no user name. You can add it in the vault's window.
- Some websites have their login in a frame of another website. The browser doesn't fill that in or offer to save it. The same goes for a page that mixes `http` and `https`.
- All pages of one website, such as `blog.example.com` and `login.example.com`, share a process. If one of them breaks out of the JavaScript engine, it can act as any other of them, also here. You still have to click on the button and on a login.
- Passwords can leave copies in memory on their way between the programs and into the page, where nothing wipes them.
- There is no offer to make up a new password.
