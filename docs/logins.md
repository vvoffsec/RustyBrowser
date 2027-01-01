# Filling in and saving logins

A login is a user name and a password for a website. [The vault](../vault/docs/vault.md), a separate program, keeps them encrypted and makes up new passwords, and the browser fills them in. The vault **isn't ready for real passwords or sign-ins yet**.

## What you see

- When you go to a field for a user name or a password, the bar at the top of the window has the button "Fill in login", beside the key of the vault. It's there for every field that a saved login fits, whether the vault has a login for it or not: the browser doesn't ask before you click.
- After a click, a list shows the saved logins of the website, with the site that they are for. If the vault is locked, it first asks who you are, in its own window. If you go to another tab or website meanwhile, there is no list. The last line opens the vault's window.
- The login that you pick is put into the page, and nothing is sent until you do that. If it was saved for another website of the same organization, the vault asks you about that first.
- Where there is only a place for a new password, such as in a form to sign up, the button is "New password" instead. If there is a place for both, "Make up a new password" is a line in the list.
- When you want a new password, the vault asks you in its own window, makes one up, saves it, and the browser puts it into the page. A short note says that it's saved, also if you have left the page by then. Once you send the form, the vault gets the user name too, without a question. If the vault is locked by then, you can do that with "Save login". If you send the form again with another user name, "Save login" makes another login with that name, and the first one stays until you delete it. If you have changed the password, you can save the login like any other.
- A few websites only take passwords with fewer than 12 characters. The vault doesn't make up such short ones, and a note says so.
- After you have signed in somewhere, the bar has the button "Save login" for two minutes, also on the next page of that tab. After a click, the vault asks in its own window whether to save it, and says if it takes the place of an older password. A newer login takes the place of one that you haven't saved. There is no button for a login that was just filled in from the vault in the same tab.
- Some websites ask for the user name first, and for the password on the next page. The browser remembers the user name for two minutes and saves both together, if both pages come from the same host in the same way, such as over `https`, and the first one says which field is for the user name or the email address.
- When the vault asks whether to save a login, you can also say that you never want that for this website. From then on, there is no button to save one there. The browser can only ask that while the vault is open, and remembers the answer until it closes. So the button is there if it couldn't ask yet, and if you take the "never" back in the vault's settings, it comes back once the browser could ask again.
- In a narrow window, the buttons are small pictures: a field with three dots for a saved login or a new password, and an arrow that leads into a tray for saving. If the address of the website couldn't be read beside them, they aren't there. If there's room for only one, it's the one for saving. The shield of the ad blocker can go while they are there.

If the vault refuses something, a short note says why, unless you said no yourself. A login that wasn't saved because of that can be saved for another two minutes.

## How it's kept safe

- Nothing is filled in without two clicks of yours, or keys: on the button, and on a login or on yes in the vault's window. A page can only make the button come and go. It can't open the list, and the browser draws both itself.
- A page doesn't get to know whether there is a vault, whether it's locked, what is in it, why nothing was filled in, or where you never want to save a login. All of that only appears in the bar, in the list, in notes of the browser and in the vault's window. There is one exception, described [below](#known-limits).
- Which website asks comes from the browser's own records, not from the page. They have the site of the tab and of every frame down to the one with the field. If those aren't all of one website, there are no buttons for that frame, because you can't see where a frame is from. The vault checks that again, and decides which logins fit, once for the list and again for the login that you pick.
- A login or a new password only goes to the page that you asked for it in. If that page is gone, it goes nowhere.
- The browser never has more than one password from the vault at a time, and wipes it once the page has it. To know that login again when it's sent, it keeps two numbers made from it with a random key, which don't say what it is. They go with the tab. For websites where you never want to save a login, it keeps such a number until it closes.
- A login that you could save is only in the browser's memory. It's wiped when it's saved, when you say no to that, two minutes after you sent it, or when its tab closes. A user name that was sent alone is wiped after two minutes too, when you send another one or a login that has a user name, or when its tab closes. It's only for passwords from pages of the same host in the same tab, over the same kind of connection. While the vault asks you about it, a login stays until you answer. Until then, a page can show the button with a login that you never typed. So read what the vault asks.
- The log never has a user name, a password or a website because of this.

A page gets the password that is filled in, and so does everything that the page lets in, such as its scripts. A website that has been taken over can read it, just as if you had typed it.

## How the parts belong together

- `vendor/servo-script` finds the fields in a page, fills them in and reads what is sent. It runs in the process of the page.
- `vendor/servo-constellation/logins.rs` keeps the last field and the last login that was sent for each tab, and `page_messages.rs` adds which website it is.
- `src/logins.rs` is the window's side: what you have asked for, what there is to save, and what the list says. The buttons are in `src/bar/view.rs`.
- `src/vault.rs` talks to the vault, one request at a time. All that is about logins runs on another thread, because the vault can wait minutes for you. Only one such request runs at a time, and another click does nothing until then.
- What the browser asks without you, which is whether you never want to save a login there, and to add a user name to a new password, doesn't count for that. The vault answers at once. If it's waiting for you, the browser doesn't wait for an answer.
- While the vault asks because of a login, other websites don't wait for it: one that you open for the first time then doesn't know you until its next page. If the vault is still asking about [a sign-in](sign-ins.md), a click on one of the buttons counts, and its turn comes after that.
- Closing the browser doesn't wait for an open question. It ends as if you had said no, and sign-ins that have changed are still saved, unless the saved ones are locked. Only Windows Hello and Touch ID can't be closed that way, and changes since they opened may be lost.

`tests/logins.rs` runs both programs on Linux, and says how.

## Known limits

- The browser can't tell whether a website took a login. So it also offers to save a wrong password.
- If a page asks for the user name alone and doesn't say so, the login that is saved on the next page has no user name. You can add it in the vault's window. If you sent an email address somewhere else on the same host just before, such as for a newsletter, that address can become the user name. The vault shows it when it asks you whether to save a login. A login with a password that it made up gets its user name without a question, and you can change it in the vault's window.
- Some websites have their login in a frame of another website. The browser doesn't fill that in or offer to save it. The same goes for a page that mixes `http` and `https`.
- All pages of one website, such as `blog.example.com` and `login.example.com`, share a process. If one of them breaks out of the JavaScript engine, it can act as any other of them, also here. You still have to click on the button and on a login.
- While the vault asks you something, its window has the keyboard, and pages can't fill the screen then. A page that tries that shortly after you clicked on a button for logins can find out that the vault is asking, and so guess that it was locked. It doesn't find out which logins are there.
- Passwords can leave copies in memory on their way between the programs and into the page, where nothing wipes them.
- The user name for a new password is what the page says that you have sent. If it's wrong, you can change it in the vault's window.
- If a form to change your password has only one place for the new one, and doesn't say which place is which, the new password goes into the place for the old one too. Then type the old one again.
- If you change the password of a login that you have already, the vault keeps the new one as another login, and the old one stays until you delete it.
