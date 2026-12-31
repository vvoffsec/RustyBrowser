# The vault

A separate program that keeps RustyBrowser's passwords, passkeys and saved sign-ins. The browser starts it and gets one item at a time, only after the person has unlocked the vault.

It is **not ready for real passwords**, and still needs a review by people outside the project. The browser starts the vault, loads sign-ins when the person opens a website, and saves them when they change. It fills in, makes up and saves [logins](../../docs/logins.md) when the person clicks on that. Only the user name for a password that the vault has made up comes without another click. It makes and uses [passkeys](../../docs/passkeys.md) for websites that ask for them.

## What it protects against

| Who is attacking | What stops them | What remains possible |
| --- | --- | --- |
| Someone with a copy of the vault file | Encryption, the master password and the device secret | Guessing a weak password, if they have the device secret too. With that and the file of sign-ins, they can also [find out](#what-copied-files-tell-without-the-password) which websites from a list the person is signed in to |
| Someone with a copy of a backup | A random 256-bit recovery code | Nothing practical, unless they find the code |
| A hacked web page | The browser's sandbox, and the browser naming the site itself | Reading a password that is filled into that same page |
| A hacked browser process | The vault asks the person, and limits how many logins it gives out | Getting some logins one by one while the vault is open, and all open sign-ins. It can also [find out](#what-a-hacked-browser-can-find-out) which websites the person uses, and [get the master password](#how-a-hacked-browser-can-get-the-master-password) by a trick |
| A program that runs as the same person | `harden` closes the vault's memory to it, if the vault is [installed right](#installing-it) | Recording keys, imitating our windows, changing how the browser starts, reading the files |
| Malware with administrator rights | Nothing reliable | Everything that is unlocked while it runs |

### What a hacked browser can find out

A browser has to ask whether there is something for a website, so a hacked one can try names from a list. The vault counts the websites, whatever is asked about them:

- **Logins, passkeys and where the person never wants to save a login**: 30 websites in 5 minutes, and only while the vault is open. For more, the person has to prove who they are. The answers can have the user names, names and ids of what is there, but no password and no key. An answer about logins also names those of related websites, such as Google and YouTube, so each of them counts too.
- **Sign-ins**: 300 websites in 5 minutes, also while the vault is locked, because the browser has to know whether unlocking is worth it. That's enough to open all tabs of last time. For more, the person has to prove who they are.
- After a no to the question about sign-ins, or a wrong password there, the answer is the same for every website until the vault is unlocked in another way, or the person proves for something else who they are. As long as the saved sign-ins don't fit the vault, neither ends it, only the person's decision about them.
- After 10 refusals in 15 minutes, everything is paused and the answer is the same for every website, until some of that time has passed or the person proves who they are.

This makes a search slow and visible, but doesn't prevent it. Locking the vault doesn't end the counts, and neither does opening it again: only time does, or the person's answer to the question that says what happened. But the counts are only in memory, so a browser that is completely taken over can start the vault again and go on with 300 more websites. So don't count on the vault to hide where the person is signed in. Once the sign-ins are open, such a browser can also change or remove them, and find out from that which ones there are.

One website, with all its subdomains, can save at most 200 sign-ins and 2 MB, of 10,000 and 64 MB for all. The fuller it is, the less one website can add: its sign-ins can only grow to a 24th of the space that's still free. So somebody would need more than a hundred domains to keep others out. New cookies of a website that are no larger than its old ones always have room.

### What copied files tell without the password

The browser asks for sign-ins before anybody has typed the master password, and the vault has to say whether unlocking is worth it. So the names of those websites are only hashed with a key from the device secret. Somebody who copies the file `sign-ins` and the device secret can try a list of websites against it without the password, as fast as they like, and learns which of them the person stays signed in to. The cookies, passwords and user names stay encrypted, and addresses that aren't on the list stay hidden. On Linux and macOS, the device secret is an ordinary file beside the others. On Windows, its copy is useless on another computer, but programs of the same person can use it on this one.

### How a hacked browser can get the master password

- It can close the vault while the person types the master password. The rest of it then goes to the browser's own window.
- It can draw a window that looks like the vault's.

With the master password and the vault's files, it can read everything. The vault can't prevent either: whoever starts a program can also end it, so a last message such as "Stop typing" wouldn't appear. Windows Hello and Touch ID make both rarer, because the person types the master password less often. If the vault's window vanishes while you type, stop, and don't go on in that browser.

### New passwords

A saved password is replaced only in a login for exactly the same host. On another host of the website, the vault makes a second login, so that a page on `blog.example.com` can't destroy the password of `example.com`. The question names the login, its address and every other website that gets the new password too. If there are more than 5, or one of them is without https, the vault makes a new login instead. The same goes for a login with an address that the vault can't read. Imports leave such addresses out and say how many there were.

The vault can also make up a password for a new login (`passwords.rs`). It always asks first, with a question of its own, and saves the login before the browser gets the password. It never replaces another one. The password has 20 characters, or fewer if the website doesn't take that many, but never fewer than 12. That's about 118 bits, or 70 for the shortest. The login has no user name at first, and once the person has sent the page's form, the browser may add it without a question. That only works for a login that the vault has made up since it started, on exactly the same host, with the right password, once, and not after the person has changed the login in the vault's window, imported something or restored a backup. If the vault was locked then, the browser can still save the login with its user name, and the vault asks about that as always. So a hacked browser can only give a name to a login whose password it got from the vault itself, and can't try passwords this way.

### Never for this website

When the vault asks whether to save a new login, the person can also say "Never for this website". That counts for the whole website with all its subdomains, with or without https. The browser asks the vault before it offers to save a login. That counts like every other question about a website, and while the vault is locked there is no answer. If the person saves a login there anyway or lets the vault make one up, the "never" is gone. They can also take it back in the settings.

Each such website is an encrypted item in the vault. So it's in backups and in files for another RustyBrowser, but not in a CSV file, and it isn't in the list of logins. It's nothing that could be missing: if only a backup has it, the vault doesn't say anything about that. An older RustyBrowser from before this can't read a vault, a backup or a file with such a website in it.

## Keys

- The **unlock key** needs the master password (Argon2id, at least 256 MiB and 3 passes) and the device secret, 32 random bytes that stay on the computer.
- It encrypts the random **root key**. From that come the key for passwords and passkeys, and the one for sign-ins, so an open sign-in key can't open passwords.
- Every item has its own random key. An encrypted list has the hash of each item, so swapped, removed or older items are noticed. The list also belongs to one start of the file, which is new with each master password, so parts of files from before and after a new password never fit together.
- The **backup key** comes from the recovery code of 24 words. The master password never opens a backup. The words are random, and other ones each time that they come to the screen. They count only once the person has typed three of them from their paper, and the vault has been made with them.
- A new recovery code always comes with a new master password and a new root key. Otherwise an older vault file would bring back the old code, and still open with the password that the person types.
- Encryption is AES-256-GCM-SIV. All keys and codes that something in a file depends on have 256 random bits, and all of this is symmetric, so it's safe from quantum computers as far as anyone knows. That includes the code of 24 words for moving to another computer.
- On Windows, the security chip seals the device secret, and then the person's account (DPAPI) seals the result. For the TPM, Microsoft documents no keys that quantum computers can't break, so the vault uses RSA there. (Newer processors with a Pluton chip will offer AES-256, but that's still a preview.) The account's encryption is symmetric and as strong as the Windows password. In some cases, such as in a company's domain or with a password reset disk, Windows also keeps a copy of its key or password locked with RSA. The master password is needed in any case. The price: if the Windows password is reset instead of changed, the vault can need the recovery code. A copy of the file `device-secret` from an older vault is sealed with RSA alone, and stays useful to an attacker until the vault gets a new device secret, such as when a backup is restored on another computer.
- If the chip wasn't ready when the device secret was made, or an older vault made it, a later start of the vault seals the same secret again. Microsoft doesn't say when a new key of the chip is safely on the disk, and a power cut may take it. So the file from before stays as `device-secret.before`, with the weaker protection that it had. It goes once the vault has opened the new file after a restart of Windows. If it has another secret, such as the person's own that came back beside a new one, it only gets another name. If an older vault made a key in the chip for it, that key stays, so that a copy of the folder from before still opens. Shutting down with fast startup doesn't count as a restart. If the new file doesn't open, the vault uses the old one and tries again. The old one only stands in for the file that replaced it, or if there is none, so it can't bring back another secret.
- The device secret is only made with a new vault. If the vault's folder comes back while the browser runs, such as with a slow drive, the vault reads the secret again when a password doesn't fit, unless a vault was open since the start.
- A new vault never takes the place of another one, also if that one comes back while the new one is being made. Then the new one is given up, and the vault file, its device secret and the sign-ins that came back stay. On file systems without hard links, such as exFAT, the last look comes right before the new file gets its name, so a tiny moment is left. If only the vault file comes back, the new device secret gets another name, so that the vault says that the right one is missing. If the program ends before that, the new one stays, and the right password doesn't fit until the right file is put back in its place.
- If the device secret is missing when the vault should open, the window says to put the files back or to start the browser again, and to restore a backup only if that doesn't help, because a restore costs the saved sign-ins. Once the vault opens, that message goes by itself.
- If the file `device-secret` vanishes while the vault runs, the vault writes it again at the next unlock, or when it asks for the master password. If the vault ends before that, only the recovery code helps, unless there is a `device-secret.before`. The vault never replaces a file that is there. But if that file can be read, and is damaged or has another secret, the vault says so after the unlock, because the next start would need the recovery code. The person can then have it repaired in the settings: the file gets another name, and the right one is written. That's refused if another vault file has taken the place of the person's, as the secret may belong to it. If the vault file is only missing, the repair works, and the vault says that the file isn't there. A restore repairs it in the same way first, so that the old vault can still be opened.
- Windows Hello and Touch ID lock a key with RSA or elliptic curves too, but only in memory, where nobody can collect it for later. Both systems decide what their prompts can use.

### Windows Hello and Touch ID

They give back a key that they have locked, and don't just answer yes. The locked key is only in the vault's memory, so each start of the vault needs the master password first. Every use asks the person again.

- **Windows Hello** has one key for the vault, made when the person turns it on. Another program of the same person can use that key too, with a prompt that looks the same, and can delete or replace it. This doesn't open the vault, because such a program lacks the locked key. At worst, the person has to type the master password.
- **Touch ID** makes a new key in the Secure Enclave each time, and other programs can't reach it. No paid developer account is needed. A finger that was added later doesn't open it.
- **Linux** has nothing like it. Its fingerprint service only answers yes or no.

### Coming back

After each start of the browser, the vault needs the master password first. It then locks away the key for passwords and passkeys behind Windows Hello or Touch ID, and wipes the open one after 5 minutes. The next unlock, each passkey, and each check of the person get the key back that way, or with the master password if the person prefers that. If the file with the sign-ins can't be read, each unlock and check needs the master password until it can. Without either of them, the vault locks after 15 minutes and always asks for the master password.

It's also made to lock within a second after the screen is locked, on Windows and macOS, and after the computer has slept. While it's open, it looks at this every second (`away.rs`), whether there is a window or not. On Windows it locks right before the computer sleeps or hibernates too, unless a question is open just then. Sign-ins stay open as always.

A yes from the system counts for nothing unless the right key comes with it. The vault remembers a print of the key together with the start of the vault file, which is new with each master password. The print says nothing about the key. So even somebody who also exchanges the vault file can't pass off another key, and a file from before the last new password needs the master password. An older file with the same master password still opens this way: see [Older files](#older-files). That key never opens the sign-ins. It's gone when the browser closes, after a new master password, and after a restore.

### The master password

`strength.rs` suggests six random words, which are 66 bits. For the person's own ideas it refuses only what is guessed first: short ones, rows of keys, repeats, the most common passwords, dates, names and fewer than four words. That's no proof that the others are good.

## What the person can do

The vault's own window sends the commands in `desk.rs`. The browser can't send them, and they don't wait behind its requests, but they do wait for a question that is open. They ignore the pauses, which are there for websites.

- Showing a login asks who is there, unless that was checked in the last 2 minutes and no other login was shown since then. So another program that uses the window right after the person unlocked it gets one login, not all of them. A login that was being edited when the vault locked counts as that one once it's back. An export always asks.
- Until the browser closes, a locked vault only opens again if it's the same one, unless the person has made a new vault, restored a backup or changed the master password since. This doesn't protect from a program that already runs as the same person.
- An item from a file of another RustyBrowser keeps its id, which is how backups are compared. But it gets a new one if the vault has another item with that id, if it lacks something that the newest backup with that id has, or if the vault can't look into the folder for backups. So it only counts as a newer version of an item if no password, user name, note or address is lost with that. Only these are compared, except for passkeys, which have to be the same in everything. If the backup's login has another name, more older passwords or more related websites, the item keeps its id all the same. A new id starts like the old one, so the vault still knows that both are versions of the same item. If a file is read and the vault then has two versions of an item, the window says so.
- An import counts as stored only after everything was read back from the disk. Its file can be deleted only then, and only if every row was understood. If a file seems to come from a program that never puts quotes around a value, all values with quotes count as not understood, as the quotes may belong to the password. But if all passwords with quotes of their own also have a comma inside, such as `"a,b"`, and no other row looks wrong, nothing gives it away, and they lose their quotes. The window says what else is in the file and not in the vault.
- An export goes to a new file that only the person can read. On a drive that doesn't know about permissions, such as most USB sticks, anyone can. If the vault is killed while it writes the file, a part of it can stay behind. So the vault first notes the path in its own folder, and after each unlock it names such a file until it's gone. On Linux and macOS it also writes down the number that the system gives the folder. So it can tell when the folder is there but its drive isn't, and a later export to the same path on another drive doesn't make it forget the first file: once that drive is back, it names the file again. If the folders on both drives have the same number, as the top folders of two USB sticks often do, or on Windows, the later export ends the first note. If a folder gets a new number, as on some USB sticks each time they are plugged in, it can happen that a finished export is named too. It never looks for such a file on another computer. It doesn't delete the file itself.
- The browser can bring the window to the front, but not more than once a second, and not right after a question. While a question is open, it can do that too if the window isn't in front, also at most once a second, and ten times for each question. Then the half second below starts again. It can't while Windows Hello or Touch ID is open, because that could take the keyboard away from the prompt. If that prompt is behind the browser, the person has to find it themselves: on Windows through the vault's window in the taskbar, on macOS by moving the browser's window away. The same goes for a question after the ten times.
- Files on other computers in the network can't be opened on Windows, also not through a drive letter such as `Z:`, because Windows would send the person's sign-in there. Copy them to this computer first.

### The window

It runs on the vault's first thread, and the session on another one. The code is in `window/`, and its comments say how the parts fit together. It's made with winit, egui and softbuffer, and draws everything itself, because graphics drivers would bring a lot of foreign code into the vault. Nothing of it is made before it's needed. After it was closed, only the connection to the system stays, which does nothing until the next time.

- A question ignores all clicks and keys until it was visible in front for half a second, and those that began before. The same goes for every new screen, and each time the window comes to the front, is uncovered, moves or changes its size, whoever did that. The time begins when the display has shown the picture, as it may hang. Only macOS doesn't say when that is, so there it begins once the picture was sent. If the window is in front already, the browser changes nothing by asking for it. A double click never answers twice, and a click that was meant for another window presses nothing. Each click or key that comes too early, and whatever the person types that a question has no use for, starts the half second again. So nothing goes on after something that was left out, as it would do something else then, such as adding a new password to the old one. A key that could press a button and comes too early, or was down before, does nothing until it's let go and pressed again. If the program stood still for a moment, whatever was pressed meanwhile doesn't count either: the half second is only over once everything that waited has been heard.
- Two things don't wait, because they can't press anything and would be missed. In the main window, a click that comes too early, such as the one that brings the window to the front, still chooses the field that it's on. And text for a field, also pasted or from an input method, and the keys that only work inside it, count at once after such a click, and after the person has gone to another page. The Tab key counts too, as it only goes on to the next field. Enter waits, and so does everything that presses a button. If the window only moves or changes its size, something in the page moves up or down, as below a new line that says what is missing, or something small was above it, while the person was using it, only clicks have to wait, and keys that press a button, such as Enter and Space: what they type in a field goes on, also in a question. A click on such a question that comes too early ends that. After the window has moved, a click only counts once the mouse has moved too, because X11 doesn't say where it is. A Wayland compositor doesn't even say that it has moved the window, so nothing waits then.
- What an input method hasn't finished stays in the field where the person sees it, and never goes to another one. A field for a password or code doesn't show it, so it's left out there. The same goes for an accent that waits for its letter. If something is left out that was meant for such a field in the main window, the field says so, because nobody would miss one of many pins. Whatever the person did at that moment saves and sends nothing, so that they can read this first. After that, they may save it as it is. If the vault locks or the window closes first, it says so when the person comes back to it. If no field has the keyboard while the person types, the main window says so.
- The Tab key comes to the no first. If nobody answers a question in time, the window stays in front, says so, and ignores what is typed until the person closes it. Otherwise the rest of a master password would go to the window behind, such as a website. If there is another question by then, the window says so before it shows that one, because a late click would be meant for the last one.
- What the person types as a password or code goes past egui into one buffer that is wiped. A shown password is drawn letter by letter, and disappears after 30 seconds or when another window comes to the front, also while it's edited. It also does when the vault locks, whoever did that, as the window hears of it at once. On Linux and Windows, the memory with the pictures that showed it goes at the same moment, also if nobody sees the window: on Wayland, the compositor has it too, and other programs may be able to open it there. The same goes for the list of logins when the vault locks, and for everything when the window closes or the vault is killed. Copies that a compositor or a graphics card makes for itself are out of reach. Notes go through egui's own text field while they're edited, which keeps copies until the person is done.
- A copied password is removed from the clipboard after 30 seconds, and the system is asked to leave it out of its history and the person's other devices. If another program is using the clipboard, the vault tries again for 5 minutes. Both that and pasting happen on threads of their own, so that a program that never answers can't stop the window. A paste that comes late is only used if it's the last one that the person asked for, and they have done nothing else since then.
- A login that is being edited stays in memory when the vault locks, or when the person goes to the settings or closes the window. It's there again in the opened vault, so that a new password isn't lost, until it's saved or canceled or the browser closes. Making another vault or restoring a backup deletes it, as that vault may be somebody else's. The window says so before that.

What it can't do:

- **X11** lets every program read the keys, the clipboard and the screen, and press keys. Only Wayland prevents that, and only as far as the compositor does. With sway, for example, other programs can open its files in `/proc` and see what is on the screen. They can also click and press keys for the person (`zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1`), or put a picture on top that lets clicks through (`zwlr_layer_shell_v1`). So they can answer a question of the vault. One for the master password needs a password that opens the vault file, and a program that can also write the vault's files can put its own vault there first: see [Older files](#older-files). The vault can't notice either of these.
- The vault asks Windows and macOS to leave the window out of screenshots and recordings. Windows doesn't promise that, and macOS 15.4 and later may capture it anyway. It's no protection from malware.
- Screen readers hear everything except passwords and codes, because any other program can ask for the same. Those programs can also press the window's buttons. On Linux, screen readers get nothing at all: that would need 65 more crates.
- On Wayland without X11, copying, pasting and dropping files don't work.
- On Linux, the window is light unless the person has chosen dark in the browser.
- On X11, input methods such as those for Chinese don't work, only accents and the Compose key: they need the variable `XMODIFIERS`, which `launch` leaves out.
- On Windows, input methods that Microsoft didn't sign don't work, as `harden` keeps all such libraries out.
- The fonts have Latin, Greek and Cyrillic letters. An address with other letters is shown in its plain form, which begins with `xn--`, and in names each such letter is shown as its code. A shown password has codes for everything that isn't on one of the more common keyboards, or that can't be seen. It takes as many lines as it needs, also while it's edited. In it, spaces at the start and the end are dots. Letters outside the English alphabet have a line below them, Cyrillic ones two, and Greek ones one below and one above, because a Cyrillic а looks just like a Latin a. So two different passwords never give the same picture, which a test checks with all letters in the fonts, but some still look much alike. Shown notes have the same signs, but line breaks and spaces at the end aren't marked there. A text field shows the codes below it, except for notes.
- The vault can't close the prompt of Windows Hello or Touch ID. While it's open, everything else that the browser or the person wants has to wait, but the vault still locks itself in time, and an answer after 2 minutes is refused. If the browser closes, the vault ends within a few seconds, also with an open prompt. But if more than about 60 MB of requests were waiting, or 1,000 of them, it may notice that only when the question is over, which takes 2 minutes at most, or longer with an open prompt.

## Older files

Someone who can write to the vault's folder can replace the complete vault file with an older copy. The vault can't tell, so this remains possible:

- **From after the last new password**: the older file opens. Newer passwords and passkeys are missing, and changed ones have their old values. The recovery code is the same one. The next backup has the older contents too, and as with every backup, it pushes out older ones in time. But if the newest backup has something that the vault lacks at an unlock, the vault goes on as if the person had restored an older backup: it names those that have more after each unlock (once per start, if the person closes the message), keeps all of them, and refuses to delete anything for good until the person says in the settings that everything is there. A new recovery code asks about that first. It remembers this in the vault file, so nothing is lost if it ends right then. This also happens if something was deleted and there couldn't be a backup after that, such as on a full disk. The vault can only tell if that newer backup is still there.
- **From before the last new password**: it opens only with the password from then, so the person's password is refused. If they type the older one anyway, or if they went back to a password that they had before, that vault is in force again after the next start of the browser, with the recovery code from then. So never use an old master password again. The vault reports backups whose names say that they are newer than the vault and whose code it doesn't know, but someone who can write to the folder can also delete or rename those. It only reads the start of such files, so that nobody can make an unlock slow with many large ones. So some of those that it names may only be damaged.

The file with the saved sign-ins can be replaced in the same way, as long as the master password is the same. That brings back sign-ins that were removed since. The vault can't tell here either.

Before the first unlock, nothing says whose vault file is there. So a program that can write the vault's files can put its own vault in place, with a password that it knows. It doesn't get the saved sign-ins, because their key is in the vault they belong to. If the file with the sign-ins doesn't fit the opened vault, the vault leaves it as it is, tells the person that the vault may have been exchanged, and neither gives nor takes any sign-ins until the person opens the right vault or chooses in the settings to start without the old ones. The right password for either vault makes it the one that was open: the other one only opens after the browser was closed. If the file is exchanged after that, the vault says so when a password doesn't fit, and not that the password is wrong. Damage near the start of the file with the sign-ins can look the same, so the message names both. A new recovery code, a restore and making a new vault also start without them, and a damaged file is replaced without a question. Passwords are different: what the person saves in a foreign vault, its owner can read, so the message says not to save any until then. All this only makes such an exchange visible. The same program could also delete the file with the sign-ins, or press that button where it can press keys, and then a foreign vault looks like a new one.

After a restore, the person has to sign in to their websites again, and the window says so before. The backup may be somebody else's, and taking the file with the sign-ins along would give all of them to that vault. A website that was opened since the browser started is different: when its cookies change, they are saved in the restored vault.

## Backups

- The names of backups are only hints for the person. Number and time are encrypted inside, and only those that the vault's own key opens are counted or compared. Empty, damaged or foreign files, copies and renamed backups change nothing.
- The vault file can have 64 MiB, but saving and importing stop 1 MiB earlier. A restored vault has to remember the backups that were there, and a new recovery code the one before it, so a full vault needs that room. If it uses some of it, the person can still delete items and change them, as long as the file gets no larger. Everything in it also fits into one file for another RustyBrowser.
- **Only older states of this vault are ever removed without asking.** Each vault has a random mark, new when it's made, when it's restored and when it turns out to be an older one, and puts it into its backups. After a restore, the vault also knows exactly which backups were there at that moment. Only those with its own mark, and those that it knows, count as older states. It names all others that its recovery code or an earlier one opens after each unlock, and leaves them alone, because another computer with the same code may have made them and they may have logins that exist nowhere else. The person can restore one, or move it to another folder. To have the logins of both, restore one, write it to a file for another RustyBrowser, restore the other and read that file.
- Neither the clock nor the numbers of backups decide whose they are. If the clock of one computer is wrong, or another vault's backup has the highest number, the vault still finds its own newest one. A backup with an impossibly high number counts as damaged, because later backups need higher ones.
- If somebody copies the vault's whole folder to another computer, with the device secret, both vaults have the same mark. Then each takes the other's backups for its own older states, and removes them in time. So set up another computer by restoring a backup there, or with a file for another RustyBrowser. On Windows, a copied device secret is useless on another computer, so this only concerns Linux and macOS.
- Backups that don't open are never removed just to make room. A new recovery code removes all older states of this vault that an old code opens, whatever their names are. If one can't be read, has a damaged start or is a link to somewhere else, the vault names it and says that nobody can tell whether an old code opens it. If the damage is in the part that depends on the code, it looks like a backup of a code that the vault doesn't know, and is named as one. Backups of another vault with that old code stay, and whoever knows the code can still read them. The vault says so.
- **A deleted item stays in older backups, unless the person deletes it for good.** Then the vault makes and checks a new backup without it, and removes all other backups of this vault that have it, also renamed and damaged ones. What else was in those goes with them.
  - A backup has the item if it has any older state of it, or its password in another item, such as after importing the same login twice. The older passwords that the vault still knows count like the current one. If the item has no password, its note counts too, but only the whole text. Next to a password it doesn't, as many logins may share a note such as "work".
  - A backup also has it if there is another version of the item, from another computer, or another item with the same name and user name, and that one has any other password or note. This is only for items that aren't in the vault any more, so older states of an item that stays don't count for this.
  - A password or note that the vault itself still has elsewhere never counts, except in an older state of the deleted item.
  - If somebody deletes an item, types it again with another name and with other secrets, and deletes that one for good, the vault can't know that they belong together.
  - The vault first names what would be lost with those backups, and deletes nothing until the person agrees. That's other deleted items that no other backup has, and items of which only another version stays, in the vault or in a backup, without the same password, user name, note or addresses. It can't say what was in damaged ones.
  - The item leaves the vault last. So if anything fails, the person still sees it and can try again.
  - Some files are only named, and nothing is deleted until the person has moved them away: a backup that isn't an older state of this vault, if it has the item or is damaged so that nobody can tell; any other file in the folder for backups that can't be read, or only in part, whatever its name is; backups with a damaged start; links with the name of a backup; and what an interrupted restore has left in the vault's own folder, if the vault can't remove it. A backup that has lost both its name and its first bytes looks like any other file, so nothing names it.
  - It isn't possible until a restore is confirmed, because the files from before it must stay.
  - It isn't possible either if the folder for backups has no backup of this vault any more, or is gone, because earlier ones may be somewhere else. The next unlock makes a new one, and then the person can go on.
  - Another program that keeps changing the vault file or its backups can keep all this from working for as long as it runs. It could delete them just as well, so the vault only says what is wrong.
  - Copies in other folders, and backups of codes that this vault doesn't know, can still have the item. The files are removed and not overwritten, so with the recovery code something may be left to find on the disk.
- After a vault was restored, all backups from before stay until the person confirms that nothing is missing. The restore names those that have something the restored vault lacks, whatever their dates say, and so does each further restore before that. Only what older states of the same vault have isn't named, because it was deleted or changed since. After each unlock until then, the vault compares them again and names those that still have more, also more than the restored backup itself if that is still there: what the person changes later in the restored vault isn't missing. It compares the password, user name, note and addresses of a login, but not its name, its older passwords and the related websites that the person allowed. After the confirmation they are older states like any other. One that couldn't be read during the restore never becomes one.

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

A computer that hibernates writes all of its memory to the disk, and the keys of an open vault with it. On Windows, the key for passwords and passkeys is wiped before that unless a question is open, but not the one for sign-ins. Only an encrypted disk protects them then.

## Where the code is

The browser uses this crate as a library without the feature `program`. Then only `launch`, `protocol.rs`, `secret.rs`, `error.rs` and what they need of `harden` are left, so that nothing of the window, the files or the encryption gets into the browser.

| File | What it does |
| --- | --- |
| `main.rs`, `session.rs`, `protocol.rs` | Starting, deciding about each request, and the list of possible requests |
| `desk.rs`, `session/orders.rs` | What the person can do in the vault's own window |
| `window.rs`, `window/` | The vault's own window |
| `setup.rs` | New vault, new password, recovery, deleting for good |
| `passwords.rs` | Making up passwords |
| `strength.rs` | Which master passwords are too weak, and suggestions |
| `store.rs`, `sign_ins.rs` | The two files |
| `recovery.rs`, `backup.rs` | The recovery code and automatic backups |
| `transfer/` | CSV import and export, and encrypted files for another RustyBrowser |
| `sites.rs` | Which logins and passkeys fit a page |
| `passkeys.rs` | Making passkeys and signing: ML-DSA if the site accepts it, otherwise ES256 |
| `harden/` | Memory that others can't read, on each system |
| `launch/`, `device/` | The private connection, and the device secret |
| `presence.rs`, `presence/` | Windows Hello and Touch ID |
| `away.rs` | Whether the screen is locked, and whether the computer has slept |
| `crypto.rs`, `secret.rs`, `files.rs` | What all of these use |

## Still missing

- Trying the window by hand on Windows and macOS. A test opens it there (`tests/window.rs`), but so far it has only been used on Linux with X11.
- Trying Touch ID on a real computer, which nobody has done yet: see `by_hand` in `presence.rs`. On Windows that test has passed with Windows Hello, but nobody has tried Windows Hello from the vault's own window.
- Locking with the screen on Linux, and before the computer sleeps on Linux and macOS. Linux says these only over D-Bus, which would need another crate. macOS says them only to a program whose first thread waits for its events, and the vault starts that only with its first window.
- Trying the lock on real computers. Nobody has yet locked a real screen or put a real computer to sleep with this code, on Windows or macOS, with or without an open question. The tests only imitate it.
- Three more ways to leave a computer: closing a remote desktop without locking it, switching to another account on a Mac, and Modern Standby on Windows, where nobody knows yet whether the vault notices it. After the usual time, the vault locks itself in all of them.
- The device secret in a security chip on Linux and macOS. There it's a file that only the person can read, so malware that copies files can take it too, and the master password carries the protection.
- Protecting the browser process, which has the sign-ins that are in use and the connection to the vault. Until then, a program of the same person that gets into it can do what a hacked browser process can. The browser can't use everything in `harden`, because JavaScript and graphics drivers need some of what that turns off. Once it's protected, `launch::check_parent` needs another way to find the browser's program on Linux.
- Signed builds, so that the vault can check who started it. For now, `launch::check_parent` only looks whether that program is in the same folder, which stops mistakes and not attackers.

## Tests

`cargo test` leaves out three kinds. The test of Windows Hello and Touch ID needs a person: see `by_hand` in `presence.rs`. On Linux without a display, the tests of the real window and the clipboard are skipped. Three of them start a display of their own, and one of those also needs `sway`. With `xvfb`, `sway`, `x11-utils` and `libxkbcommon-x11-0` installed, this runs them:

    NEEDS_DISPLAY=1 xvfb-run -a -s -noreset cargo test

The attacks on the real program need a build that types the password by itself:

    cargo test --features test-prompts --test attacks

One of the tests goes through all screens of the window. This writes pictures of them to a folder, light and dark:

    PICTURES=/some/folder cargo test --lib window::pictures
