//! Opens a real page in the browser and lets the page report what works.

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use headers::{HeaderMapExt, SecWebsocketAccept, SecWebsocketKey};
use http::HeaderMap;
#[cfg(target_os = "linux")]
use rustls::pki_types::pem::PemObject;
#[cfg(target_os = "linux")]
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
#[cfg(target_os = "linux")]
use x11rb::connection::Connection;
#[cfg(target_os = "linux")]
use x11rb::protocol::Event;
#[cfg(target_os = "linux")]
use x11rb::protocol::xproto::{
    AtomEnum, AutoRepeatMode, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ChangeKeyboardControlAux,
    ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    GetPropertyReply, ImageFormat, InputFocus, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyPressEvent,
    MOTION_NOTIFY_EVENT, PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, StackMode,
    WindowClass,
};
#[cfg(target_os = "linux")]
use x11rb::protocol::xtest::ConnectionExt as _;
#[cfg(target_os = "linux")]
use x11rb::wrapper::ConnectionExt as _;

/// Uses fonts, compiled JavaScript, time zones, cookies, storage, an image from another site and
/// messages, then reports to the server it came from.
///
/// The page sends a port to its frame, which is from another site and so in another process. The
/// frame sends another port back through that one, and both sides use it. A large message has to
/// wait until the first port has arrived.
const PAGE: &str = r#"<!DOCTYPE html>
<span id="narrow">iiiiiiiiii</span><br><span id="wide">WWWWWWWWWW</span>
<script>
const width = id => document.getElementById(id).getBoundingClientRect().width;
let sum = 0;
for (let i = 0; i < 3e6; i++) sum = (sum + i * 7) % 1000003;
document.cookie = "name=value; SameSite=None; Secure";
localStorage.setItem("name", "value");
const image = new Image();
const loaded = new Promise(done => image.onload = image.onerror = done);
image.src = "http://OTHER_SITE/image.svg";
const ports = new Promise(done => onmessage = ({ data, origin, source, ports: [port] }) => {
    const channel = new MessageChannel();
    if (data === "ready") {
        source.postMessage("port", origin, [channel.port2]);
        channel.port1.postMessage(new Uint8Array(8e6));
        channel.port1.onmessage = ({ ports: [inner] }) => {
            inner.onmessage = event =>
                done(origin === "http://OTHER_SITE" && event.data === "back" && event.origin === "");
            inner.postMessage("there");
        };
    } else {
        const large = new Promise(done => port.onmessage = ({ data }) => done(data.length === 8e6));
        channel.port1.onmessage = async ({ data }) => {
            channel.port1.postMessage("back");
            done(origin === "http://OTHER_SITE" && data === "there" && await large);
        };
        port.postMessage("inner", [channel.port2]);
    }
});
if (parent !== window) parent.postMessage("ready", "http://OTHER_SITE");
const broadcast = new Promise(done =>
    new BroadcastChannel("name").onmessage = ({ data }) => done(data === "worker"));
const worker = new Worker(URL.createObjectURL(new Blob([
    "new BroadcastChannel('name').postMessage('worker')"])));
Promise.all([ports, broadcast, loaded]).then(([ports, broadcast]) => fetch("/report/" + location.hostname + "?" + new URLSearchParams({
    fonts: width("narrow") > 0 && width("wide") > 2 * width("narrow"),
    script: sum === EXPECTED_SUM,
    time_zone: new Date().toLocaleString("en", { timeZone: "Asia/Tokyo" }) !==
        new Date().toLocaleString("en", { timeZone: "America/New_York" }),
    cookies: document.cookie === "name=value",
    storage: localStorage.getItem("name") === "value",
    image: image.naturalWidth === 7,
    ports,
    broadcast,
})));
</script>
"#;

/// Sends copies of requests, and then a form to an address that wants a password.
const PAGE_THAT_SENDS_BODIES: &str = r#"<!DOCTYPE html>
<form method=post action="http://name:password@HOST/body?form"><input name=name value=value></form>
<script>
const stream = new ReadableStream({ start(controller) {
    controller.enqueue(new Uint8Array(1000));
    controller.enqueue(new Uint8Array(2000));
    controller.close();
} });
(async () => {
    const bodies = { text: "some text", blob: new Blob([new Uint8Array(3e6)]), stream, moved: "text" };
    for (const [name, body] of Object.entries(bodies)) {
        const request = new Request("/body?" + name, { method: "POST", body, duplex: "half" });
        const clone = request.clone();
        for (const copy of [request, clone.clone(), clone]) await fetch(copy).catch(() => {});
    }
    const cancelled = new AbortController();
    const start = new ReadableStream({ start: controller => controller.enqueue(new Uint8Array(1000)) });
    setTimeout(() => cancelled.abort(), 1000);
    await fetch("/body?cancelled", { method: "POST", body: start, duplex: "half", signal: cancelled.signal })
        .catch(() => {});
    // These keep their bytes in the first Blob until someone reads them.
    const part = new Blob(["0123456789"]).slice(2, 8);
    await part.text();
    for (const [name, body] of [["moved", part], ["small", part.slice(0, 2)]])
        await fetch("/body?" + name, { method: "POST", body }).catch(() => {});
    document.querySelector("form").submit();
})();
</script>
"#;

/// Laying out this many boxes inside each other takes more stack than there is. That ends the
/// process at once on every system, and Rust can't catch it like a panic. Twice as many would take
/// four times as long, which is minutes on a slow computer.
const CRASH: &str = r#"document.body.innerHTML = "<div>".repeat(6000);"#;

/// Lets a frame from another site crash, then opens a normal page in it.
const PAGE_AROUND_CRASH: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/crash_when_told"></iframe>
<script>
const frame = document.querySelector("iframe");
frame.onload = () => {
    // The next page in the frame is the crash page.
    frame.onload = () => {
        frame.onload = null;
        fetch("/report/" + location.hostname + "?still works");
        frame.src = "http://OTHER_SITE/opened";
    };
    frame.contentWindow.postMessage("crash", "*");
};
</script>
"#;

/// Sends a frame from another site far more than may wait for it. The test stops the process of the
/// frame before that.
#[cfg(target_os = "linux")]
const PAGE_AROUND_STOPPED: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/opened"></iframe>
<script>
const frame = document.querySelector("iframe");
frame.onload = () => {
    // The next page in the frame is the crash page.
    frame.onload = () => fetch("/report/" + location.hostname + "?replaced");
    fetch("/report/" + location.hostname + "?loaded");
    let left = 300;
    const send = () => {
        frame.contentWindow.postMessage("x".repeat(1e6), "*");
        if (--left) setTimeout(send, 10);
    };
    setTimeout(send, 3000);
};
</script>
"#;

/// Removes a frame from another site that never does anything else again. When the time of its
/// process is up, opens a new one from that site.
#[cfg(target_os = "linux")]
const PAGE_AROUND_BUSY: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/busy"></iframe>
<script>
onload = () => setTimeout(() => {
    document.querySelector("iframe").remove();
    fetch("/report/" + location.hostname + "?removed");
    setTimeout(() => {
        const frame = document.createElement("iframe");
        frame.src = "http://OTHER_SITE/opened";
        document.body.append(frame);
    }, 10000);
}, 3000);
</script>
"#;

/// Is too busy to answer while the page in its frame, from another site, goes to two addresses.
/// Then it can open a page there itself.
const PAGE_AROUND_QUICK_LOADS: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/quick"></iframe>
<script>
const frame = document.querySelector("iframe");
frame.onload = () => {
    frame.onload = () => fetch("/report/" + location.hostname + "?loaded");
    frame.contentWindow.postMessage("go", "*");
    const start = Date.now();
    while (Date.now() < start + 1500);
    THEN
};
</script>
"#;

/// A long title with characters that the system can't show or that change the order of the text.
const PAGE_WITH_ODD_TITLE: &str = r#"<!DOCTYPE html>
<script>
document.title = "[127.0.0.1] a\0b\x1b[31m\u202ec " + "x".repeat(4e7);
fetch("/report/" + location.hostname + "?opened");
</script>
"#;

/// Opens a page of another site, and keeps changing its own title meanwhile.
const PAGE_WITH_LATE_TITLES: &str = r#"<!DOCTYPE html>
<title>old words</title>
<script>
const wait = time => { for (const end = Date.now() + time; Date.now() < end;); };
setTimeout(() => {
    location = "http://OTHER_SITE/slow";
    setTimeout(() => {
        for (let i = 0; i < 20; i++) {
            wait(300);
            document.title = "old words " + i;
        }
    }, 30);
}, 1000);
</script>
"#;

/// Opens a page of another site that goes back, and is too busy to say its own title again then.
const PAGE_TO_GO_BACK_TO: &str = r#"<!DOCTYPE html>
<title>first words</title>
<script>
const wait = time => { for (const end = Date.now() + time; Date.now() < end;); };
let opened = false;
onpageshow = () => {
    if (opened) return document.title = "last words";
    opened = true;
    setTimeout(() => {
        location = "http://OTHER_SITE/goes_back";
        setTimeout(() => wait(5000), 30);
    }, 1000);
};
</script>
"#;

/// Fills the history with addresses of `SIZE` characters, and then changes the last one very often.
#[cfg(target_os = "linux")]
const PAGE_WITH_LONG_HISTORY: &str = r#"<!DOCTYPE html>
<script>
onload = () => setTimeout(() => {
    for (let i = 0; i < 45; i++) location.hash = i + "x".repeat(SIZE);
    for (let i = 0; i < 3000; i++) history.replaceState(null, "", CHANGED);
    fetch("/report/history?" + history.length);
});
</script>
"#;

/// Uses the history, its frames, focus, messages and canvases. The frame is from another site, and
/// sends back what it gets.
const PAGE_WITH_FRAMES: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/in_frame"></iframe>
<canvas width="600" height="600"></canvas>
<script>
const next = (target, name) =>
    new Promise(done => target.addEventListener(name, done, { once: true }));
const report = results =>
    fetch("/report/" + location.hostname + "?" + new URLSearchParams(results));
const newContext = (width, height) =>
    Object.assign(document.createElement("canvas"), { width, height }).getContext("2d");
const colour = (context, x, y) => context.getImageData(x, y, 1, 1).data.join();
const GREEN = "0,128,0,255";
const describe = async value => {
    if (value instanceof Error) return value.name + value.message + value.stack;
    if (value instanceof File) return value.name + value.type + await value.text();
    if (value instanceof ImageData) return "" + value.data;
    if (value instanceof DataView) return "" + new Uint8Array(value.buffer);
    if (value instanceof DOMPoint) return JSON.stringify(value);
    if (value instanceof Map || value instanceof Set) value = [...value];
    if (value === null || typeof value !== "object" || value instanceof RegExp) return "" + value;
    return Promise.all(Object.keys(value).map(async key => key + ":" + await describe(value[key])));
};
(async () => {
    const other = document.querySelector("iframe");
    const { data: frame } = await next(window, "message");

    const bytes = Uint8Array.of(1, 2, 3);
    const file = new File(["text"], "name €", { type: "a/b" });
    const point = new DOMPoint(1, 2);
    const value = {
        texts: ["", "ascii", "ü", "€"],
        numbers: [1, 1.5, null, true, -(1n << 70n), new Date(5)],
        lists: new Map([[/a/g, new Set([point, point])]]),
        error: new RangeError("message"),
        views: [new DataView(new ArrayBuffer(9), 1), new Float64Array(2), new ImageData(2, 1)],
        file,
        bytes,
    };
    const before = JSON.stringify(await describe(value));
    other.contentWindow.postMessage(value, "*", [bytes.buffer]);
    const { data: back } = await next(window, "message");
    const same = JSON.stringify(await describe(back)) === before && bytes.length === 0;

    const added = document.createElement("iframe");
    added.srcdoc = "text";
    const loaded = next(added, "load");
    document.body.append(added);
    await loaded;
    const both = frames.length === 2 && added.contentDocument.body.textContent === "text";
    added.remove();

    for (let i = 0; i < 60; i++) history.pushState(i, "", "?" + i);
    const { length } = history;
    history.back();
    const { state } = await next(window, "popstate");

    const canvas = document.querySelector("canvas");
    const context = canvas.getContext("2d");
    context.fillStyle = "green";
    context.fillRect(0, 0, 600, 600);
    const small = newContext(20, 20);
    small.drawImage(canvas, 0, 0);
    const copied = colour(small, 10, 10);
    context.clearRect(0, 0, 600, 600);
    context.font = "100px sans-serif";
    context.fillText("W", 0, 100);
    const text = context.getImageData(0, 0, 100, 100).data.some(value => value > 0);
    canvas.width = 5;
    const cleared = colour(context, 0, 0);
    const huge = newContext(1e6, 1e6);
    huge.fillRect(0, 0, 10, 10);
    const picture = new Image();
    picture.src = canvas.toDataURL();
    await picture.decode();

    other.contentWindow.focus();
    report({
        frame,
        same,
        added: both && frames.length === 1,
        history: length + "," + state,
        canvas: colour(context, 0, 0) === cleared && copied === GREEN && text,
        picture: picture.naturalWidth === 5,
    });
})();
</script>
"#;

/// Looks at the page around it, which is from another site.
const PAGE_IN_FRAME: &str = r#"<!DOCTYPE html>
<script>
onload = () => parent.postMessage(
    top === parent && parent.length === 1 && parent[0] === window
        && location.ancestorOrigins[0] === "http://OTHER_SITE", "*");
onmessage = ({ data }) => parent.postMessage(data, "*");
onfocus = () => fetch("/report/" + location.hostname + "?focused");
</script>
"#;

/// Uses what the browser process keeps for a page under a number or an id.
const KEPT_BY_THE_BROWSER: &str = r#"
const read = address => fetch(address).then(answer => answer.text()).catch(String);
(async () => {
    const address = URL.createObjectURL(new Blob(["contents"]));
    const file = await read(address) === "contents" && await read(address) === "contents";
    URL.revokeObjectURL(address);
    const ended = await read(address) !== "contents";
    sessionStorage.setItem("name", "value");
    history.pushState("first", "");
    history.pushState("second", "");
    const back = new Promise(done => onpopstate = ({ state }) => done(state === "first"));
    history.back();
    fetch("/report/" + location.hostname + "?" + new URLSearchParams({
        file,
        ended,
        session: sessionStorage.getItem("name") === "value",
        back: await back,
    }));
})();
"#;

const QUICK_LOADS: &str = r#"<body><script>
onmessage = () => {
    location = "/first";
    setTimeout(() => location = "/opened", 300);
};
</script>"#;

/// Every frame says what it may do. The first one has frames of its own, which inherit its limits.
const PAGE_AROUND_SANDBOX: &str = r#"<!DOCTYPE html>
<iframe sandbox="allow-scripts" src="http://OTHER_SITE/sandboxed"></iframe>
<iframe sandbox="allow-scripts allow-same-origin" src="http://OTHER_SITE/says?own"></iframe>
<iframe sandbox="allow-scripts" src="http://OTHER_SITE/script"></iframe>
<iframe src="http://OTHER_SITE/script"></iframe>
<script>
const said = [];
onmessage = ({ data }) => {
    said.push(data);
    if (said.length === 6) fetch("/report/said?" + said.sort().join());
};
</script>
"#;

const SANDBOXED: &str = r#"<!DOCTYPE html>
<script>onmessage = ({ data }) => parent.postMessage(data, "*");</script>
<iframe src="/says?nested"></iframe>
<iframe srcdoc="<script>parent.postMessage('srcdoc-' + origin, '*')</script>"></iframe>
<iframe sandbox="allow-scripts allow-same-origin" src="/says?inner"></iframe>
"#;

const SAYS: &str = r#"<body><script>
let cookies = "none";
try { document.cookie = "a=b; SameSite=None; Secure"; cookies = document.cookie.includes("a=b"); } catch {}
parent.postMessage(location.search.slice(1) + "-" + cookies, "*");
</script>"#;

/// Replaces itself with the result of a script.
const SCRIPT: &str = r#"<body><script>
onload = () => location = "javascript:'<body onload=parent.postMessage(\"script\",\"*\")>'";
</script>"#;

/// Sends too much to a port that is on its way inside a message that nobody has read yet.
const PAGE_WITH_TOO_MUCH_WAITING: &str = r#"
const [outer, inner, last] = Array.from({ length: 3 }, () => new MessageChannel());
outer.port1.postMessage("port", [inner.port2]);
for (let i = 0; i < 5; i++) inner.port1.postMessage(new Uint8Array(40 << 20));
inner.port1.postMessage("end");
let large = 0;
last.port2.onmessage = () => outer.port2.onmessage = ({ ports: [port] }) =>
    port.onmessage = ({ data }) => {
        if (data !== "end") large++;
        else fetch("/report/waiting?" + large);
    };
last.port1.postMessage("");
"#;

/// Sends a port and a message for it to a frame from another site, gets the port back while the
/// frame is still busy, and sends it there again. That's before the frame has returned the message,
/// or while it is on its way here. The message can also move together with the port.
const PAGE_AROUND_PORT: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/sends_port_back?HOW"></iframe>
<script>
const channel = new MessageChannel();
const frame = document.querySelector("iframe").contentWindow;
onload = () => {
    frame.postMessage("first", "*", [channel.port2]);
    setTimeout(() => channel.port1.postMessage("kept"), "HOW" === "late" ? 1000 : 0);
};
onmessage = ({ ports: [port] }) => setTimeout(() => {
    for (const end = Date.now() + TIME; Date.now() < end;);
    frame.postMessage("second", "*", [port]);
    channel.port1.postMessage("arrived");
    if ("HOW" === "late") channel.port1.close();
}, 300);
</script>
"#;

const SENDS_PORT_BACK: &str = r#"
const got = [];
onmessage = ({ data, ports: [port] }) => {
    if (data === "second")
        return port.onmessage = ({ data }) => {
            if (got.push(data) === 2) fetch("/report/port?" + got.join("-"));
        };
    const wait = (time) => { for (const end = Date.now() + time; Date.now() < end;); };
    const send = () => {
        parent.postMessage("", "*", [port]);
        wait(2500);
    };
    if (location.search === "?at_once") send();
    else if (location.search === "?late") setTimeout(() => {
        // The message for the port gets here, but not into the port.
        wait(1000);
        send();
    }, 500);
    else setTimeout(send);
};
"#;

/// Gets a port back from a frame or worker that ends before it has returned the port's messages.
const PAGE_WITH_PORT_BACK: &str = r#"
const channel = new MessageChannel();
const gotBack = ({ ports: [port] }) => {
    document.querySelector("iframe")?.remove();
    port.onmessage = ({ data }) => fetch("/report/port?" + data);
    channel.port1.postMessage("arrived");
};
if (location.search === "?worker") {
    const worker = new Worker(URL.createObjectURL(new Blob([`
        onmessage = ({ ports }) => setTimeout(() => {
            postMessage("", ports);
            for (const end = Date.now() + 500; Date.now() < end;);
            close();
        });`])));
    worker.onmessage = gotBack;
    worker.postMessage("", [channel.port2]);
} else {
    onmessage = gotBack;
    const frame = document.createElement("iframe");
    frame.src = "http://OTHER_SITE/stays_busy";
    frame.onload = () => frame.contentWindow.postMessage("", "*", [channel.port2]);
    document.body.append(frame);
}
"#;

/// Sends a port to a worker or a frame, gets it back, and sends it there again, while that is still
/// busy and hasn't got what waited for the port the first time.
const PAGE_WITH_QUICK_PORTS: &str = r#"
const script = `
    const busy = () => { for (const end = Date.now() + 100; Date.now() < end;); };
    const send = (data, ports) =>
        self.document ? parent.postMessage(data, "*", ports) : postMessage(data, ports);
    let first = true;
    onmessage = ({ ports: [port] }) => {
        if (first) {
            const own = new MessageChannel();
            own.port2.onmessage = () => {
                send("back", [port]);
                if (!self.document) busy();
            };
            own.port1.postMessage("");
        } else port.onmessage = ({ data }) => send(data, []);
        first = !first;
    };`;
const isFrame = location.search === "?frame";
let target;
let channel;
let rounds = 0;
let last = "nothing";
// Long before the test gives up, so that it can say what is missing.
setTimeout(() => fetch(`/report/ports?${last}_after_${rounds}`), 100000);
const next = () => {
    channel = new MessageChannel();
    send(channel.port2);
};
const send = port => isFrame ? target.postMessage("", "*", [port]) : target.postMessage("", [port]);
const got = ({ data, ports: [port] }) => {
    last = data;
    if (data === "back") {
        send(port);
        channel.port1.postMessage("arrived");
        if (isFrame) for (const end = Date.now() + 100; Date.now() < end;);
    } else if (++rounds < 30) next();
    else fetch("/report/ports?" + rounds);
};
if (isFrame) {
    onmessage = got;
    const frame = document.createElement("iframe");
    frame.srcdoc = "<body><script>" + script + "</" + "script>";
    frame.onload = () => {
        target = frame.contentWindow;
        next();
    };
    document.body.append(frame);
} else {
    target = new Worker(URL.createObjectURL(new Blob([script])));
    target.onmessage = got;
    next();
}
"#;

/// Lets 80 MB wait for a port that nobody gets, because the frame shows another site by then. Then
/// sends a large message to a port on its way.
const PAGE_WITH_LOST_PORT: &str = r#"
const frame = document.querySelector("iframe");
const lost = new MessageChannel();
frame.contentWindow.postMessage("", "http://nobody.example", [lost.port2]);
for (let i = 0; i < 2; i++) lost.port1.postMessage(new Uint8Array(40 << 20));
const [outer, inner, last] = Array.from({ length: 3 }, () => new MessageChannel());
outer.port1.postMessage("port", [inner.port2]);
inner.port1.postMessage(new Uint8Array(40 << 20));
inner.port1.postMessage("end");
let large = 0;
last.port2.onmessage = () => outer.port2.onmessage = ({ ports: [port] }) =>
    port.onmessage = ({ data }) => {
        if (data !== "end") large++;
        else fetch("/report/waiting?" + large);
    };
last.port1.postMessage("");
"#;

/// Leaves many ports behind a few times, then waits for a port from another site.
const PAGE_AFTER_MANY_PORTS: &str = r#"
const round = +location.search.slice(1);
if (round < 3) {
    for (let i = 0; i < 9000; i++) new MessageChannel();
    setTimeout(() => location.replace("?" + (round + 1)), 1000);
} else {
    onmessage = ({ ports }) => fetch("/report/ports?" + ports.length);
    document.body.append(Object.assign(document.createElement("iframe"), {
        src: "http://OTHER_SITE/sends_port" }));
    onload = () => setTimeout(() => fetch("/report/ports?none"), 5000);
}
"#;

/// Looks how long the browser process takes to answer while a frame from another site sends large
/// messages or storage events to many pages.
const PAGE_AROUND_BROADCASTS: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/broadcastsQUERY"></iframe>
<script>
let longest = 0;
onmessage = () => {
    const start = performance.now();
    setInterval(() => {
        const asked = performance.now();
        history.length;
        longest = Math.max(longest, performance.now() - asked);
    }, 10);
    onmessage = () => {
        const all = performance.now() - start;
        console.log(`The longest answer took ${longest} of ${all} ms`);
        fetch("/report/quick?" + (longest < all / 4));
    };
};
</script>
"#;

const BROADCASTS: &str = r#"
const channel = new BroadcastChannel("name");
let loaded = 0;
let left = 100;
for (let i = 0; i < 20; i++) {
    const frame = document.createElement("iframe");
    frame.src = "/gets_broadcasts";
    frame.onload = () => {
        if (++loaded < 20) return;
        parent.postMessage("start", "*");
        for (let i = 0; i < 5; i++) {
            if (location.search === "?storage") localStorage.key = String(i).repeat(4 << 20);
            else channel.postMessage(new Uint8Array(4 << 20));
        }
    };
    document.body.append(frame);
}
onmessage = () => { if (!--left) parent.postMessage("end", "*"); };
"#;

/// Puts a page with ports into its frame again each time the process of the frame has ended.
#[cfg(target_os = "linux")]
const PAGE_AROUND_ENDING: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/leaves_ports"></iframe>
<script>
const frame = document.querySelector("iframe");
let ended = false;
frame.onload = () => {
    if (ended) frame.src = "http://OTHER_SITE/leaves_ports";
    else frame.contentWindow.postMessage("", "*");
    ended = !ended;
};
</script>
"#;

/// Uses ports and broadcast channels in several workers, and lets 80 MB wait for a port. Only says
/// so once the page around it knows that it has loaded, because its process ends right after that.
#[cfg(target_os = "linux")]
const LEAVES_PORTS: &str = r#"
const [outer, inner] = [new MessageChannel(), new MessageChannel()];
outer.port1.postMessage("port", [inner.port2]);
for (let i = 0; i < 2; i++) inner.port1.postMessage(new Uint8Array(40 << 20));
const script = URL.createObjectURL(new Blob([
    "self.kept = [new MessageChannel(), new BroadcastChannel('name')]; postMessage('')"]));
const workers = Array.from({ length: 5 }, () => new Worker(script));
Promise.all([self, ...workers].map(sender => new Promise(done => sender.onmessage = done)))
    .then(() => setTimeout(() => fetch("/report/ports?left"), 200));
"#;

const PAGE_THAT_GOES_BACK: &str = r#"<!DOCTYPE html>
<title>second words</title>
<script>setTimeout(() => history.back(), 1000)</script>
"#;

/// Has no title for a while.
const SLOW_PAGE: &str = r#"<!DOCTYPE html>
<script>
for (const end = Date.now() + 3000; Date.now() < end;);
document.title = "new words";
</script>
"#;

/// The files in the frames report something if they run as pages.
const PAGE_AROUND_FILES: &str = r#"<!DOCTYPE html>
<iframe src="http://OTHER_SITE/file?saved"></iframe>
<iframe src="http://OTHER_SITE/file?unknown"></iframe>
<iframe src="/file?saved"></iframe>
<iframe src="/file?text"></iframe>
<script>
onload = () => setTimeout(() => fetch("/report/" + location.hostname + "?waited"), 3000);
</script>
"#;

/// Shows something of another site in a frame without an address of its own.
const PAGE_AROUND_LETTER: &str = r#"<!DOCTYPE html>
<iframe srcdoc='<iframe src="http://OTHER_SITE/letter"></iframe>'></iframe>
"#;

const LETTER: &str = r#"<!DOCTYPE html>
<iframe name="empty"></iframe>
<a href="about:blank" target="empty"></a>
<script>
onload = () => {
    document.links[0].click();
    setTimeout(() => {
        const base = document.querySelector("iframe").contentDocument.baseURI;
        fetch("/report/" + location.hostname + "?" + (base.includes("private") ? "leaked" : "fine"));
    }, 1000);
};
</script>
"#;

/// Asks for the same addresses with and without cookies, twice each, on its own and on another
/// site. Then it changes something there, and asks again. The answers without cookies can be read
/// by every site.
const PAGE_WITH_AND_WITHOUT_COOKIES: &str = r#"<!DOCTYPE html>
<script>
const ask = async (address, credentials, cache) => {
    const mode = credentials === "include" ? "no-cors" : "cors";
    return (await fetch(address, { credentials, cache, mode })).text().catch(String);
};
(async () => {
    const results = {};
    for (const [name, site] of [["own", ""], ["other", "http://OTHER_SITE"]]) {
        await ask(site + "/by_cookie?sign_in", "include");
        for (const kind of ["default", "force-cache", "checked"]) {
            const path = "by_cookie?" + name + "-" + kind;
            const address = site + "/" + path;
            const cache = kind === "force-cache" ? kind : "default";
            const seen = [];
            for (const credentials of ["include", "include", "omit", "omit"])
                seen.push(await ask(address, credentials, cache));
            // Has cookies only until it's sent on to the other site.
            if (name === "other") seen.push(await ask("/moved" + path, "same-origin", cache));
            results[name + "-" + kind] = seen;
        }
        for (const changed of ["/by_cookie?", "/by_cookie_too?"]) {
            const address = name + "-default";
            await fetch(site + changed + address,
                { method: "POST", mode: "no-cors", credentials: "omit" });
            for (const credentials of ["include", "omit"])
                await ask(site + "/by_cookie?" + address, credentials);
        }
    }
    fetch("/report/seen?" + new URLSearchParams(results));
})();
</script>
"#;

/// Gets an answer that the browser may use once more while it asks for a new one. By then, the
/// address leads to the other site.
const PAGE_WITH_LATE_REFRESH: &str = r#"<!DOCTYPE html>
<script>
(async () => {
    for (const path of ["/by_cookie?sign_in", "/refreshed", "/refreshed"])
        await (await fetch(path, { mode: "no-cors" })).text();
})();
</script>
"#;

/// Runs scripts in other frames and the page around them by opening `javascript:` addresses there.
/// Each script reports to the origin that it ran in. The second frame has another port, so it's
/// another origin of the same site, in the same process.
const PAGE_WITH_SCRIPTS_FOR_FRAMES: &str = r#"<!DOCTYPE html>
<iframe name="own" src="/script_for_parent"></iframe>
<iframe name="other" src="http://localhost:OTHER_PORT/script_for_parent"></iframe>
<iframe name="shown" src="/in_shown"></iframe>
<iframe name="hidden" src="/in_hidden"></iframe>
<iframe name="linked" src="/in_linked"></iframe>
<iframe name="blank" src="/in_blank"></iframe>
<a href="/says_referrer?linked" target="linked"></a>
<script>
const run = (from, to) => open(`javascript:void fetch("/report/${from}-to-${to}?ran")`, to);
const loaded = name => new Promise(done =>
    document.querySelector(`[name=${name}]`).addEventListener("load", done, { once: true }));
onload = async () => {
    run("page", "other");
    run("page", "own");
    run("page", "_self");
    const all = ["shown", "hidden", "linked", "blank"].map(loaded);
    open("/says_referrer?shown", "shown");
    open("/says_referrer?hidden", "hidden", "noreferrer");
    document.querySelector("a").click();
    open("about:blank", "blank");
    await Promise.all(all);
    const { baseURI } = frames.blank.document;
    fetch("/report/blank?" + (baseURI === document.baseURI));
    // Blank pages belong to the page that asks for them, not to the one around them.
    frames.other[0].location.replace("about:blank");
    frames.other[1].location = "about:blank";
    // Long enough for the scripts that must not run.
    setTimeout(async () => {
        const bases = [0, 1].map(frame => {
            try {
                return frames.other[frame].document.baseURI === document.baseURI;
            } catch (error) {
                return error.name;
            }
        });
        await fetch("/report/located?" + bases);
        fetch("/report/end?waited");
    }, 3000);
};
</script>
"#;

const SCRIPT_FOR_PARENT: &str = r#"<body><iframe></iframe><iframe></iframe><script>
for (const to of ["_parent", "_top"])
    open(`javascript:void fetch("/report/${name}-to-${to}?ran")`, to);
</script>"#;

/// The first frame looks for the others by their names, before and after two of them go to other
/// origins.
const PAGE_WITH_NAMED_FRAMES: &str = r#"<!DOCTYPE html>
<iframe name="asks" src="OWN/asks_for_names"></iframe>
<iframe name="same" src="OWN/named"></iframe>
<iframe name="near" src="NEAR/named"></iframe>
<iframe name="far" src="FAR/named"></iframe>
<iframe name="twice" src="NEAR/named"></iframe>
<iframe name="twice" src="OWN/named"></iframe>
<iframe name="former" src="OWN/named?renamed"></iframe>
<iframe name="goes_near" src="OWN/named"></iframe>
<iframe name="goes_far" src="OWN/named"></iframe>
<iframe name="boxed" src="OWN/named" sandbox="allow-scripts"></iframe>
<iframe name="empty"></iframe>
<script>
const go = (name, address) => new Promise(done => {
    const frame = document.querySelector(`[name=${name}]`);
    frame.onload = done;
    frame.src = address;
});
onload = () => frames[0].postMessage("before", "*");
onmessage = async () => {
    await Promise.all([go("goes_near", "NEAR/named"), go("goes_far", "FAR/named")]);
    frames[0].postMessage("after", "*");
};
</script>
"#;

const NAMED: &str = r#"<body><script>
window.answer = 42;
if (location.search) name = location.search.slice(1);
</script>"#;

/// Every way to ask has to give the same answer, and the same one for every name that isn't found.
const ASKS_FOR_NAMES: &str = r#"<body><script>
const look = name => {
    const ways = [
        () => parent[name].answer,
        () => name in parent && 42,
        () => Object.getOwnPropertyDescriptor(parent, name).value.answer,
    ].map(way => {
        try {
            return String(way());
        } catch (error) {
            return String(error);
        }
    });
    return [...new Set(ways)].join(" or ");
};
onmessage = async ({ data }) => {
    const names = ["same", "near", "far", "twice", "former", "renamed", "goes_near", "goes_far",
        "boxed", "empty"];
    const refused = look("nothing");
    const answers = names.map(name => [name, look(name)]).filter(([, answer]) => answer !== refused);
    const found = answers.map(([name, answer]) => answer === "42" ? name : `${name}: ${answer}`);
    const listed = Object.getOwnPropertyNames(parent).filter(name => names.includes(name));
    await fetch(`/report/${data}?${refused.split(":")[0]},${found},${listed}`);
    parent.postMessage("", "*");
};
</script>"#;

/// Tries to share a cookie and its origin with everyone who has a name under the same domain.
const PAGE_ON_SHARED_DOMAIN: &str = r#"<body><script>
const shared = location.hostname.split(".").slice(1).join(".");
document.cookie = "own=a";
document.cookie = "shared=a; Domain=" + shared;
let domain = "refused";
try { document.domain = shared; domain = document.domain; } catch {}
fetch("/report/" + location.hostname + "?" + document.cookie + "," + domain);
</script>"#;

/// Loads what is only for its own site from a server of that site, and goes to a page of another
/// site, which asks for the same. The port of the server is in the address.
const PAGE_WITH_PRIVATE_ANSWERS: &str = r#"<!DOCTYPE html>
<body><script>
const server = "http://localhost:" + location.search.slice(1) + "/for_site/";
SHARED
(async () => {
    await (await fetch(server + "account", { headers: { "X-Auth-Token": "a" } })).text();
    await loaded("script", server + "profile");
    await loaded("iframe", server + "page");
    location = "http://OTHER_SITE/without_private_answers" + location.search;
})();
</script>
"#;

const PAGE_WITHOUT_PRIVATE_ANSWERS: &str = r#"<!DOCTYPE html>
<body><script>
const server = "http://localhost:" + location.search.slice(1) + "/for_site/";
SHARED
(async () => {
    const account = await (await fetch(server + "account", { cache: "force-cache" })).text();
    await loaded("script", server + "profile");
    await loaded("iframe", server + "page");
    const headers = { "X-Forwarded-Host": "other" };
    await (await fetch(server + "loader", { headers, cache: "reload" })).text();
    await fetch("/report/other?" + new URLSearchParams({ account, profile: window.profile }));
    location = "http://OTHER_SITE/after_other_site" + location.search;
})();
</script>
"#;

const PAGE_AFTER_OTHER_SITE: &str = r#"<!DOCTYPE html>
<body><script>
const server = "http://localhost:" + location.search.slice(1) + "/for_site/";
SHARED
loaded("script", server + "loader", "anonymous").then(() =>
    fetch("/report/own?" + new URLSearchParams({ loader: window.loader })));
</script>
"#;

/// Puts an element with this address in the page, and waits until it's there.
const LOADED: &str = r#"
const loaded = (name, src, crossOrigin = null) => new Promise(done => {
    const element = Object.assign(document.createElement(name), { onload: done, onerror: done });
    if (crossOrigin) element.crossOrigin = crossOrigin;
    element.src = src;
    document.body.append(element);
});
"#;

/// Two pages of a site that use the same things, each opened twice by the other one. After that,
/// the person's steps back and forward are taken too.
const PAGE_WITH_SHARED_PARTS: &str = r#"<!DOCTYPE html>
<style>@font-face { font-family: tiny; src: url(/for_site/font); }</style>
<body style="font-family: tiny">text<script>
SHARED
const count = +(sessionStorage.getItem("count") ?? 0);
sessionStorage.setItem("count", count + 1);
const worker = () => new Promise(done => {
    const source = `importScripts("${location.origin}/for_site/in_worker"); postMessage("")`;
    new Worker(URL.createObjectURL(new Blob([source]))).onmessage = done;
});
const shown = () => new Promise(done => addEventListener("pageshow", done, { once: true }));
onload = async () => {
    await loaded("script", "/for_site/profile");
    await loaded("iframe", "http://OTHER_SITE/for_site/page");
    await worker();
    // A page that is left before it has the whole answer isn't kept.
    await (await fetch("/report/visit?" + location.pathname)).text();
    if (count < 3) {
        const other = location.pathname.endsWith("first") ? "second" : "first";
        // A page that is asked for from itself would replace its entry in the history.
        setTimeout(() => location = "/for_site/" + other, 0);
    } else {
        history.back();
    }
    await shown();
    if (count === 2) history.forward();
    else fetch("/report/end?" + location.pathname);
};
</script>
"#;

/// Has ads that the lists in `lists` know, and says which of them can be seen.
const PAGE_WITH_ADS: &str = r#"<!DOCTYPE html>
<body><div class="ad-banner-300">parsed</div><div id="late">late</div><div id="around"></div>
<div id="fine">fine</div><iframe src="/ad_right.html"></iframe>
<script>
const load = address => new Promise(done => {
    const image = new Image();
    image.onload = () => done("loaded");
    image.onerror = () => done("blocked");
    image.src = address;
});
const frame = () => new Promise(done => requestAnimationFrame(done));
onload = async () => {
    const report = new URLSearchParams();
    report.set("image", await load("/image.svg"));
    report.set("ad", await load("/x-ad-sidebar.png"));
    report.set("moved", await load("/moved_to_ad"));
    late.className = "ad-banner-250x600";
    around.innerHTML = '<p><b class="ad-banner-5">inner</b>';
    await frame();
    await frame();
    for (const each of document.querySelectorAll("div:not(#around), b"))
        report.set(each.textContent, getComputedStyle(each).display);
    fetch("/report/page?" + report);
};
</script>
"#;

/// What [`PAGE`] reports when everything works.
const GOOD: &str = "fonts=true&script=true&time_zone=true&cookies=true&storage=true&image=true\
     &ports=true&broadcast=true";

/// On Linux, each browser has a screen of its own: a page that others cover slows down, and only one
/// window gets the keys. The folder is the one for its files.
struct Browser(
    Child,
    #[cfg(target_os = "linux")] Screen,
    #[cfg(target_os = "linux")] PathBuf,
);

impl Browser {
    fn open(address: &str, temporary: &Path) -> Self {
        Self::start(&mut Self::command(address, temporary))
    }

    fn command(address: &str, temporary: &Path) -> Command {
        // Files don't go to the folder of whoever runs this.
        let downloads = temporary.join("downloads").display().to_string();
        let folders = format!("XDG_DOWNLOAD_DIR=\"{downloads}\"");
        std::fs::write(temporary.join("user-dirs.dirs"), folders).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustybrowser"));
        command
            .arg(address)
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, temporary)))
            // Whoever runs this may have switched off animations.
            .env("XDG_CONFIG_HOME", temporary)
            // Nor do these pages get into their history.
            .envs(["XDG_DATA_HOME", "LOCALAPPDATA"].map(|name| (name, temporary)))
            .stderr(Stdio::piped());
        if cfg!(target_os = "macos") {
            command.env("HOME", temporary);
        }
        command
    }

    #[cfg(not(target_os = "linux"))]
    fn start(command: &mut Command) -> Self {
        Self(command.spawn().unwrap())
    }

    #[cfg(target_os = "linux")]
    fn start(command: &mut Command) -> Self {
        let screen = Screen::new();
        if command.get_envs().any(|(name, _)| name == "XMODIFIERS") {
            InputMethod::start(&screen);
        }
        command.env_remove("WAYLAND_DISPLAY");
        // Nor does the desktop show its own windows, such as the one for printing.
        command.env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null");
        let browser = command.env("DISPLAY", &screen.name).spawn().unwrap();
        let mut envs = command.get_envs();
        let temporary = envs.find_map(|(name, value)| value.filter(|_| name == "TMPDIR"));
        let temporary = temporary.unwrap().into();
        Self(browser, screen, temporary)
    }

    /// Passes on what the browser prints, and sends the lines about crashes.
    fn crashes(&mut self) -> Receiver<String> {
        let (sender, crashes) = channel();
        let lines = BufReader::new(self.0.stderr.take().unwrap()).lines();
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                eprintln!("{line}");
                if line.starts_with("A page crashed") {
                    let _ = sender.send(line);
                }
            }
        });
        crashes
    }
}

/// How many crashes a browser that has ended told of. On macOS, a program that another test started at
/// the same moment can keep its output open.
fn count(crashes: &Receiver<String>) -> usize {
    let next = || crashes.recv_timeout(Duration::from_secs(5)).ok();
    std::iter::from_fn(next).count()
}

impl Drop for Browser {
    fn drop(&mut self) {
        // Content processes notice that the browser is gone, and end too.
        let _ = self.0.kill();
        let _ = self.0.wait();
        // Why a page crashed, for example.
        if std::thread::panicking()
            && let Some(errors) = self.0.stderr.take()
        {
            let lines = BufReader::new(errors).lines().map_while(Result::ok);
            lines.for_each(|line| eprintln!("{line}"));
        }
    }
}

#[cfg(target_os = "linux")]
struct Screen {
    server: Child,
    name: String,
}

#[cfg(target_os = "linux")]
impl Screen {
    fn new() -> Self {
        let mut server = Command::new("Xvfb")
            // It chooses a free number, and writes it to the standard output once it's ready.
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "1280x1024x24",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the tests need Xvfb");
        let mut number = String::new();
        let mut output = BufReader::new(server.stdout.take().unwrap());
        output.read_line(&mut number).unwrap();
        let name = format!(":{}", number.trim());
        Self { server, name }
    }

    /// Also returns the window that contains all others.
    fn connect(&self) -> (impl Connection + use<>, u32) {
        let (display, screen) = x11rb::connect(Some(&self.name)).unwrap();
        let root = display.setup().roots[screen].root;
        (display, root)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

#[test]
#[ignore = "opens a browser window"]
fn pages_and_frames_from_other_sites_work() {
    let (port, reports) = serve();
    let temporary = temporary_folder("sites");
    // Sends the browser on to 127.0.0.1, which needs a process of its own.
    let browser = Browser::open(&format!("http://localhost:{port}/moved"), &temporary);
    let results = wait_for_reports(&reports, 2);
    let cache_on_disk = temporary.join("cache.sqlite3").exists();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    // The frame is sent on to another site too. Each process can only use the cookies of the site
    // that it was started for, so these only work if both moved to a new one.
    let expected = ["127.0.0.1", "localhost"].map(|site| (site.to_owned(), GOOD.to_owned()));
    assert_eq!(results, BTreeMap::from(expected));
    assert!(!cache_on_disk, "the web cache was written to disk");
}

#[test]
#[ignore = "opens a browser window"]
fn ads_are_not_loaded_or_shown() {
    let (port, reports) = serve();
    let temporary = temporary_folder("ads");
    // The lists leave ads on `localhost` and 127.0.0.1 alone.
    let hosts = temporary.join("hosts");
    std::fs::write(&hosts, "127.0.0.1 site.example").unwrap();
    let address = format!("http://site.example:{port}/with_ads");
    let browser = Browser::start(Browser::command(&address, &temporary).env("HOST_FILE", hosts));
    let mut results = wait_for_reports(&reports, 1);
    results.extend(reports.try_iter());
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    let good = "image=loaded&ad=blocked&moved=blocked&parsed=none&late=none&inner=none&fine=block";
    assert_eq!(results, BTreeMap::from([("page".into(), good.into())]));
}

#[test]
#[ignore = "opens a browser window"]
fn frames_history_and_canvases_work() {
    let (port, reports) = serve();
    let temporary = temporary_folder("frames");
    let mut browser = Browser::open(&format!("http://localhost:{port}/with_frames"), &temporary);
    let _ = browser.crashes();
    let results = wait_for_reports(&reports, 2);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    // The history of a tab has room for 50 pages.
    let good = "frame=true&same=true&added=true&history=50%2C58&canvas=true&picture=true";
    let expected = [("localhost", good), ("127.0.0.1", "focused")]
        .map(|(site, report)| (site.to_owned(), report.to_owned()));
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn pages_get_back_what_the_browser_keeps_for_them() {
    let (port, reports) = serve();
    let temporary = temporary_folder("kept");
    let browser = Browser::open(&format!("http://localhost:{port}/kept"), &temporary);
    let report = reports.recv_timeout(Duration::from_secs(120));
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    let (_, report) = report.expect("the page didn't report");
    assert_eq!(report, "file=true&ended=true&session=true&back=true");
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_from_a_file_loads_no_other_file() {
    let (port, reports) = serve();
    let temporary = temporary_folder("file");
    let picture = r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"/>"#;
    std::fs::write(temporary.join("picture.svg"), picture).unwrap();
    let page = format!(
        r#"<script>
        const load = src => new Promise(done => {{
            const image = new Image();
            image.onload = () => done(true);
            image.onerror = () => done(false);
            image.src = src;
        }});
        (async () => {{
            const inside = await load(`data:image/svg+xml,{picture}`);
            const beside = await load("picture.svg");
            const own = await fetch(location, {{ mode: "no-cors" }}).then(() => true, () => false);
            const said = new URLSearchParams({{ inside, beside, own }});
            fetch("http://localhost:{port}/report/file?" + said, {{ mode: "no-cors" }});
        }})();</script>"#
    );
    let path = temporary.join("page.html");
    std::fs::write(&path, page).unwrap();
    let address = servo_url::ServoUrl::from_file_path(path).unwrap();
    let browser = Browser::open(address.as_str(), &temporary);
    let results = wait_for_reports(&reports, 1);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert_eq!(results["file"], "inside=true&beside=false&own=true");
}

#[test]
#[ignore = "opens a browser window"]
fn only_so_much_waits_for_a_port_on_its_way() {
    let results = open_and_report("/too_much_waiting", "waiting", 1);
    assert_eq!(results["waiting"], "2");
}

#[test]
#[ignore = "opens a browser window"]
fn a_port_can_be_sent_on_before_it_has_arrived() {
    for path in [
        "/around_port?0",
        "/around_port?4000",
        "/around_port?0&at_once",
        "/around_port?0&late",
    ] {
        let results = open_and_report(path, "port", 1);
        assert_eq!(results["port"], "kept-arrived", "{path}");
    }
}

/// The first of four messages makes the frame send the port on. Two more wait in the port, and the
/// last one is on its way to it.
#[test]
#[ignore = "opens a browser window"]
fn a_port_can_be_sent_on_while_it_is_read() {
    let html = "Content-Type: text/html";
    let page = r#"<iframe src="FAR/frame"></iframe><script>SAY
        const { port1, port2 } = new MessageChannel();
        onload = () => {
            frames[0].postMessage("", "*", [port2]);
            setTimeout(() => [1, 2, 3].forEach(i => port1.postMessage(i)), 500);
            setTimeout(() => port1.postMessage(4), 1500);
        };
        let got = "";
        onmessage = ({ ports: [port] }) => port.onmessage = ({ data }) => {
            got += data;
            if (got.length === 3) say(got), say("end");
        };</script>"#;
    let frame = r#"<script>onmessage = ({ ports: [port] }) => setTimeout(() => {
        for (const end = Date.now() + 1000; Date.now() < end;);
        port.onmessage = () => parent.postMessage("", "*", [port]);
        }, 1000);</script>"#;
    let pages = vec![("/", html, page), ("/frame", html, frame)];
    assert_eq!(say_in_order("read-port", pages.leak()), ["234"]);
}

#[test]
#[ignore = "opens a browser window"]
fn a_port_still_works_if_its_last_page_ends_too_early() {
    for path in ["/port_back?worker", "/port_back?frame"] {
        let results = open_and_report(path, "port-back", 1);
        assert_eq!(results["port"], "arrived", "{path}");
    }
}

#[test]
#[ignore = "opens a browser window"]
fn a_port_can_come_back_at_once() {
    for path in ["/quick_ports?worker", "/quick_ports?frame"] {
        let results = open_and_report(path, "quick-ports", 1);
        assert_eq!(results["ports"], "30", "{path}");
    }
}

#[test]
#[ignore = "opens a browser window"]
fn a_lost_port_leaves_room_for_others() {
    let results = open_and_report("/lost_port", "lost-port", 1);
    assert_eq!(results["waiting"], "1");
}

#[test]
#[ignore = "opens a browser window"]
fn ports_of_closed_pages_make_room_for_new_ones() {
    let results = open_and_report("/many_ports?0", "ports", 1);
    assert_eq!(results["ports"], "1");
}

#[test]
#[ignore = "opens a browser window"]
fn large_broadcasts_only_hold_up_their_own_site() {
    for path in ["/around_broadcasts", "/around_broadcasts?storage"] {
        let results = open_and_report(path, "broadcasts", 1);
        assert_eq!(results["quick"], "true", "{path}");
    }
}

/// The server is much faster than the page can take the answer.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_fast_server_does_not_fill_the_browser() {
    let (port, reports) = serve();
    let temporary = temporary_folder("fast-server");
    let browser = Browser::open(&format!("http://localhost:{port}/reads_much"), &temporary);
    let results = wait_for_reports(&reports, 1);
    let status = std::fs::read_to_string(format!("/proc/{}/status", browser.0.id())).unwrap();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    // The page may get an error if it's too slow, but it has to get to know.
    assert_eq!(results["read"], "all");
    let most = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
    let kilobytes = most.unwrap().trim().trim_end_matches(" kB");
    assert!(kilobytes.parse::<usize>().unwrap() < 600 * 1024, "{most:?}");
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn ports_go_with_their_process() {
    let (port, reports) = serve();
    let temporary = temporary_folder("ending");
    let address = format!("http://localhost:{port}/around_ending");
    let mut browser = Browser::open(&address, &temporary);
    let _ = browser.crashes();
    let id = browser.0.id();
    let mut sizes = vec![];
    for _ in 0..10 {
        if reports.recv_timeout(Duration::from_secs(120)).is_err() {
            break;
        }
        let open_files = std::fs::read_dir(format!("/proc/{id}/fd")).unwrap().count();
        let status = std::fs::read_to_string(format!("/proc/{id}/status")).unwrap();
        let memory = status.lines().find_map(|line| line.strip_prefix("VmRSS:"));
        let kilobytes = memory.unwrap().trim().trim_end_matches(" kB");
        sizes.push((open_files, kilobytes.parse::<usize>().unwrap() / 1024));
        // The process of the frame started last.
        let children = Command::new("pgrep")
            .args(["-n", "-P", &id.to_string()])
            .output()
            .unwrap();
        let frame = String::from_utf8(children.stdout).unwrap();
        assert!(send("-KILL", frame.trim()));
    }
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert_eq!(sizes.len(), 10, "a page didn't open");
    let (files, megabytes) = sizes[9];
    assert!(files < sizes[1].0 + 30, "files stay open: {sizes:?}");
    assert!(megabytes < 600, "memory stays in use: {sizes:?}");
}

#[test]
#[ignore = "opens a browser window"]
fn a_crashed_frame_leaves_the_page_around_it_alone() {
    let (port, reports) = serve();
    let temporary = temporary_folder("frame");
    let mut browser = Browser::open(&format!("http://localhost:{port}/around_crash"), &temporary);
    let crashes = browser.crashes();
    let results = wait_for_reports(&reports, 2);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    let expected = [("localhost", "still%20works"), ("127.0.0.1", "opened")]
        .map(|(site, report)| (site.to_owned(), report.to_owned()));
    assert_eq!(results, BTreeMap::from(expected));
    assert_eq!(count(&crashes), 1);
}

#[test]
#[ignore = "opens a browser window"]
fn a_crashed_page_does_not_load_again_by_itself() {
    let (port, reports) = serve();
    let temporary = temporary_folder("page");
    let mut browser = Browser::open(&format!("http://localhost:{port}/crash"), &temporary);
    let crashes = browser.crashes();
    let opened = reports.recv_timeout(Duration::from_secs(120));
    // The page needs long to crash on a slow computer.
    let crashed = crashes.recv_timeout(Duration::from_secs(300));
    // Long enough to load the page again and crash again.
    let opened_again = reports.recv_timeout(Duration::from_secs(10));
    let ended = browser.0.try_wait().unwrap();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert!(opened.is_ok(), "the page didn't open");
    assert!(crashed.is_ok(), "the browser didn't notice the crash");
    assert!(opened_again.is_err(), "the page opened again");
    assert_eq!(count(&crashes), 0, "it crashed again");
    assert_eq!(ended, None, "the browser ended together with the page");
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_that_stops_reading_is_replaced() {
    let (port, reports) = serve();
    let temporary = temporary_folder("stopped");
    let mut browser = Browser::open(
        &format!("http://localhost:{port}/around_stopped"),
        &temporary,
    );
    let crashes = browser.crashes();
    let loaded = wait_for_reports(&reports, 2);
    // The process of the frame started last.
    let browser_id = browser.0.id().to_string();
    let children = Command::new("pgrep")
        .args(["-n", "-P", &browser_id])
        .output()
        .unwrap();
    let frame = String::from_utf8(children.stdout).unwrap();
    let stopped = Command::new("kill")
        .args(["-STOP", frame.trim()])
        .status()
        .unwrap();
    let replaced = reports.recv_timeout(Duration::from_secs(120));
    drop(browser);
    // It can't notice by itself that the browser is gone.
    let still_there = Command::new("kill")
        .args(["-KILL", frame.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    let _ = std::fs::remove_dir_all(&temporary);
    let expected = [("127.0.0.1", "opened"), ("localhost", "loaded")]
        .map(|(site, report)| (site.to_owned(), report.to_owned()));
    assert_eq!(loaded, BTreeMap::from(expected));
    assert!(stopped.success());
    assert_eq!(
        replaced,
        Ok(("localhost".to_owned(), "replaced".to_owned()))
    );
    assert_eq!(count(&crashes), 1);
    assert!(!still_there.success(), "the process was still there");
}

/// Hacked processes don't end by themselves either.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_busy_process_ends_after_its_last_page() {
    let (port, reports) = serve();
    let temporary = temporary_folder("busy");
    let mut browser = Browser::open(&format!("http://localhost:{port}/around_busy"), &temporary);
    let crashes = browser.crashes();
    let next_report = || reports.recv_timeout(Duration::from_secs(120));
    let opened = next_report();
    // The process of the frame started last.
    let children = Command::new("pgrep")
        .args(["-n", "-P", &browser.0.id().to_string()])
        .output()
        .unwrap();
    let frame = String::from_utf8(children.stdout).unwrap();
    // While these are open, the browser doesn't see that the process has ended. The new frame must
    // not get into the old process then.
    let files = open_files(frame.trim());
    let removed = next_report();
    let was_there = send("-0", frame.trim());
    let opened_again = next_report();
    drop(files);
    let start = Instant::now();
    while send("-0", frame.trim()) && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let is_there = send("-0", frame.trim());
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert_eq!(opened, Ok(("127.0.0.1".to_owned(), "opened".to_owned())));
    assert_eq!(removed, Ok(("localhost".to_owned(), "removed".to_owned())));
    assert!(was_there, "the process ended at once");
    assert_eq!(opened_again, opened);
    assert!(!is_there, "the process was still there");
    assert_eq!(count(&crashes), 0);
}

#[test]
#[ignore = "opens a browser window"]
fn the_last_of_two_quick_loads_in_a_frame_wins() {
    for (path, last) in [("/around_quick", "opened"), ("/around_quick_own", "own")] {
        let results = open_and_report(path, "quick", 2);
        let expected = [("localhost", "loaded"), ("127.0.0.1", last)]
            .map(|(site, report)| (site.to_owned(), report.to_owned()));
        assert_eq!(results, BTreeMap::from(expected), "{path}");
    }
}

/// The second one comes while the browser still decides about the first.
#[test]
#[ignore = "opens a browser window"]
fn the_last_of_two_addresses_wins_if_it_may_open() {
    for path in ["/two_at_once", "/one_and_refused"] {
        let results = open_and_report(path, "at-once", 1);
        let expected = [("localhost".to_owned(), "opened".to_owned())];
        assert_eq!(results, BTreeMap::from(expected), "{path}");
    }
}

/// Here, the first one is allowed already, and waits for a server. In the second case it goes on in
/// another process.
#[test]
#[ignore = "opens a browser window"]
fn the_newest_load_of_a_tab_wins() {
    const OPENED: (&str, &str, &str) = (
        "/opened",
        "Content-Type: text/html",
        "<script>SAY say('opened'); wait(2000).then(() => say('end'));</script>",
    );
    const SLOW: (&str, &str, &str) = (
        "/slow",
        "Content-Type: text/html",
        "<script>SAY say('slow');</script>",
    );
    const START: &str = r#"<script>onload = () => setTimeout(() => {
        location = "/first";
        setTimeout(() => location = "/opened", 500);
    });</script>"#;
    let start = ("/", "Content-Type: text/html", START);
    let said = say_in_order(
        "newest-load",
        &*vec![start, ("/first", "Location: /slow", ""), SLOW, OPENED].leak(),
    );
    assert_eq!(said, ["opened"]);
    let said = say_in_order(
        "newest-load-elsewhere",
        &*vec![start, ("/first", "Location: FAR/slow", ""), SLOW, OPENED].leak(),
    );
    assert_eq!(said, ["opened"]);
}

/// The way back works while another page loads, also if that is one from the history that never
/// answers.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn nothing_holds_up_the_way_back() {
    // Both with Alt.
    const LEFT: u8 = 113;
    const RIGHT: u8 = 114;
    let press = |browser: &Browser, arrow, times| {
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let focus = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
        focus.unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let input = |event, key| {
            let input = display.xtest_fake_input(event, key, 0, root, 0, 0, 0);
            input.unwrap().check().unwrap();
        };
        input(KEY_PRESS_EVENT, 64);
        for _ in 0..times {
            input(KEY_PRESS_EVENT, arrow);
            input(KEY_RELEASE_EVENT, arrow);
            std::thread::sleep(Duration::from_millis(100));
        }
        input(KEY_RELEASE_EVENT, 64);
        std::thread::sleep(Duration::from_secs(4));
        let pixel = display.get_image(ImageFormat::Z_PIXMAP, window, 200, 200, 1, 1, !0);
        <[u8; 3]>::try_from(&pixel.unwrap().reply().unwrap().data[..3]).unwrap()
    };
    const GREEN: [u8; 3] = [0, 255, 0];
    const RED: [u8; 3] = [0, 0, 255];
    // The first page is green, and goes on only once.
    const FIRST: (&str, &str, &str) = (
        "/",
        "Content-Type: text/html",
        r#"<body style="background: lime"><script>onload = () => setTimeout(() => {
            if (!sessionStorage.length) {
                sessionStorage.seen = "yes";
                location = "/only-once";
            }
        }, 200);</script>"#,
    );
    let (_, shown) = say_and_look(
        "back-from-a-load",
        &[
            FIRST,
            (
                "/only-once",
                "Content-Type: text/html",
                r#"<script>SAY onload = () => setTimeout(() => {
                    say("end").then(() => location = "/very-slow");
                }, 200);</script>"#,
            ),
            (
                "/very-slow",
                "Content-Type: text/html",
                r#"<body style="background: red">"#,
            ),
        ],
        |browser| press(browser, LEFT, 1),
    );
    assert_eq!(shown, GREEN, "a load undid the step back");
    let (_, shown) = say_and_look(
        "back-from-a-step",
        &[
            FIRST,
            (
                "/only-once",
                "Content-Type: text/html",
                r#"<script>SAY onload = () => setTimeout(() => {
                    say("only-once").then(() => location = "/step?0");
                }, 200);</script>"#,
            ),
            // The browser only keeps the last pages.
            (
                "/step",
                "Content-Type: text/html",
                r#"<body style="background: red"><script>SAY onload = () => setTimeout(() => {
                    const step = +location.search.slice(1);
                    if (step < 25) {
                        location = `/step?${step + 1}`;
                    } else {
                        say("end").then(() => history.go(-26));
                    }
                });</script>"#,
            ),
        ],
        |browser| press(browser, LEFT, 1),
    );
    assert_eq!(shown, GREEN, "a step that never ends held up the next");

    // Has two entries, and has to load again each time, which takes a second.
    const TWICE: (&str, &str, &str) = (
        "/",
        "Content-Type: text/html",
        r#"<script>location.replace("/slow")</script>"#,
    );
    const SLOW: (&str, &str, &str) = (
        "/slow",
        "Content-Type: text/html",
        r#"<body style="background: lime"><script>
        onbeforeunload = () => {};
        onload = () => setTimeout(() => {
            if (!sessionStorage.length) {
                sessionStorage.seen = "yes";
                history.pushState(1, "");
                location = "/next";
            }
        }, 200);</script>"#,
    );
    // The third press is one too many.
    for times in [2, 3] {
        let (_, shown) = say_and_look(
            "back-twice",
            &[
                TWICE,
                SLOW,
                (
                    "/next",
                    "Content-Type: text/html",
                    r#"<body style="background: red"><script>SAY onload = () => {
                        setInterval(() => history.forward(), 50);
                        say("end");
                    };</script>"#,
                ),
            ],
            |browser| press(browser, LEFT, times),
        );
        assert_eq!(shown, GREEN, "{times} steps back");
    }
    let (_, shown) = say_and_look(
        "back-and-forward",
        &[
            TWICE,
            SLOW,
            (
                "/next",
                "Content-Type: text/html",
                r#"<body style="background: red"><script>SAY onload = () => {
                    say("end").then(() => wait(700)).then(() => {
                        history.pushState(2, "");
                        location.hash = "3";
                    });
                };</script>"#,
            ),
        ],
        |browser| [LEFT, RIGHT].map(|arrow| press(browser, arrow, 1)),
    );
    assert_eq!(shown, [GREEN, RED]);

    // The frame covers the page, and its first page isn't kept.
    const FRAME: (&str, &str, &str) = (
        "/slow",
        "Content-Type: text/html",
        r#"<body style="background: lime"><script>
        onbeforeunload = () => {};
        onload = () => setTimeout(() => {
            if (!sessionStorage.frame) {
                sessionStorage.frame = "yes";
                location = "/next";
            }
        }, 200);</script>"#,
    );
    const NEXT: (&str, &str, &str) = (
        "/next",
        "Content-Type: text/html",
        r#"<body style="background: red"><script>SAY onload = () => say("end");</script>"#,
    );
    const AROUND: (&str, &str, &str) = (
        "/",
        "Content-Type: text/html",
        r#"<style>iframe { position: fixed; inset: 0; border: 0; width: 100%; height: 100% }
        </style><iframe src="/slow"></iframe>"#,
    );
    let (_, shown) = say_and_look("back-in-a-frame", &[AROUND, FRAME, NEXT], |browser| {
        press(browser, LEFT, 1)
    });
    assert_eq!(shown, GREEN, "the page before in the frame");

    // The step back also changes the frame of the page that is left, and that never answers.
    let (_, shown) = say_and_look(
        "back-with-a-frame",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body style="background: lime"><script>
                onpageshow = ({ persisted }) => setTimeout(() => {
                    if (persisted) {
                        history.forward();
                    } else {
                        location = "/around";
                    }
                }, 500);</script>"#,
            ),
            (
                "/around",
                "Content-Type: text/html",
                r#"<body style="background: red"><iframe src="/only-once"></iframe><script>
                onmessage = () => history.go(-2);</script>"#,
            ),
            (
                "/only-once",
                "Content-Type: text/html",
                r#"<script>SAY
                onbeforeunload = () => {};
                onload = () => setTimeout(() => {
                    say("only-once").then(() => location = "/inner");
                }, 200);</script>"#,
            ),
            (
                "/inner",
                "Content-Type: text/html",
                r#"<script>SAY onload = () => {
                    say("end").then(() => parent.postMessage("", "*"));
                };</script>"#,
            ),
        ],
        |browser| press(browser, LEFT, 0),
    );
    assert_eq!(shown, RED, "a frame held up the next step");
}

#[test]
#[ignore = "opens a browser window"]
fn sandboxed_frames_and_their_frames_still_work() {
    let results = open_and_report("/around_sandbox", "sandbox", 1);
    let said = "inner-none,nested-none,own-true,script,script,srcdoc-null";
    assert_eq!(results["said"], said);
}

#[test]
#[ignore = "opens a browser window"]
fn a_form_is_only_sent_as_far_as_the_servers_want() {
    let results = open_and_report("/form", "form", 4);
    let site = "http://localhost:PORT/";
    let expected = [
        ("sent", format!("POST {site} name=value")),
        ("again", format!("POST {site} name=value")),
        ("done", format!("GET {site} ")),
        ("elsewhere", format!("GET {site} ")),
    ]
    .map(|(path, request)| (path.to_owned(), request));
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn requests_are_sent_with_their_whole_body_each_time() {
    let (port, reports) = serve();
    let temporary = temporary_folder("bodies");
    let browser = Browser::open(&format!("http://localhost:{port}/sends_bodies"), &temporary);
    let expected = [
        "text 9 of 9",
        "text 9 of 9",
        "text 9 of 9",
        "blob 3000000 of 3000000",
        "blob 3000000 of 3000000",
        "blob 3000000 of 3000000",
        "stream 3000 in chunks",
        "stream 3000 in chunks",
        "stream 3000 in chunks",
        "moved 4 of 4",
        "again 4 of 4",
        "moved 4 of 4",
        "again 4 of 4",
        "moved 4 of 4",
        "again 4 of 4",
        "moved 6 of 6",
        "again 6 of 6",
        "small 2 of 2",
        "form 10 of 10",
        "form 10 of 10 with a password",
    ];
    let mut bodies: Vec<String> = (0..=expected.len())
        .map_while(|_| reports.recv_timeout(Duration::from_secs(60)).ok())
        .map(|(_, report)| report)
        .collect();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    // The server can notice this one after the next requests.
    let cancelled = bodies.iter().position(|body| body == "cancelled broke off");
    bodies.remove(cancelled.expect("the cancelled one arrived whole"));
    assert_eq!(bodies, expected);
}

#[test]
#[ignore = "opens a browser window"]
fn files_to_save_and_text_do_not_run_as_pages() {
    let results = open_and_report("/around_files", "files", 1);
    let expected = [("localhost".to_owned(), "waited".to_owned())];
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn a_frame_does_not_learn_the_address_of_the_page_around_it() {
    let results = open_and_report("/around_letter?private", "letter", 1);
    let expected = [("127.0.0.1".to_owned(), "fine".to_owned())];
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_that_only_leads_to_itself_does_not_block_the_tab() {
    let results = open_and_report("/around_loop", "loop", 1);
    let expected = [("localhost".to_owned(), "loaded".to_owned())];
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn answers_to_requests_with_cookies_are_kept_apart_from_others() {
    let (port, reports) = serve();
    let temporary = temporary_folder("cookies");
    let address = format!("http://localhost:{port}/with_and_without_cookies");
    let browser = Browser::open(&address, &temporary);
    let mut requests = Vec::new();
    let mut seen = None;
    while let Ok((name, report)) = reports.recv_timeout(Duration::from_secs(60)) {
        if name == "seen" {
            seen = Some(report);
            break;
        }
        requests.push(report);
    }
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);

    // The page can't read what another site answers to a request with cookies.
    let expected_seen = "own-default=yes%2Cyes%2Cno%2Cno&own-force-cache=yes%2Cyes%2Cno%2Cno\
         &own-checked=yes%2Cyes%2Cno%2Cno&other-default=%2C%2Cno%2Cno%2Cno\
         &other-force-cache=%2C%2Cno%2Cno%2Cno&other-checked=%2C%2Cno%2Cno%2Cno";
    assert_eq!(seen.as_deref(), Some(expected_seen), "{requests:#?}");
    // Only the first of two equal requests reaches the server, unless it wants to be asked again.
    let mut expected = Vec::new();
    for site in ["own", "other"] {
        let mut add = |line: &str| expected.push(line.replace("SITE", site));
        add("GET /by_cookie?SITE-default yes");
        add("GET /by_cookie?SITE-default no");
        add("GET /by_cookie?SITE-force-cache yes");
        add("GET /by_cookie?SITE-force-cache no");
        add("GET /by_cookie?SITE-checked yes");
        add("GET /by_cookie?SITE-checked yes, not changed");
        add("GET /by_cookie?SITE-checked no");
        add("GET /by_cookie?SITE-checked no, not changed");
        if site == "other" {
            add("GET /by_cookie?SITE-checked no, not changed");
        }
        // What is changed without cookies has to be asked again with them too.
        for changed in ["by_cookie", "by_cookie_too"] {
            add(&format!("POST /{changed}?SITE-default no"));
            add("GET /by_cookie?SITE-default yes");
            add("GET /by_cookie?SITE-default no");
        }
    }
    assert_eq!(requests, expected);
}

#[test]
#[ignore = "opens a browser window"]
fn a_late_refresh_does_not_take_cookies_to_another_site() {
    let results = open_and_report("/late_refresh", "refresh", 1);
    let expected = [("request", "GET /by_cookie?refreshed no")]
        .map(|(name, request)| (name.to_owned(), request.to_owned()));
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn scripts_for_other_pages_only_run_in_the_same_origin() {
    let (port, reports) = serve();
    let (other_port, other_reports) = serve();
    let temporary = temporary_folder("scripts");
    let address = format!("http://localhost:{port}/scripts_for_frames?{other_port}");
    let browser = Browser::open(&address, &temporary);
    let mut results = BTreeMap::new();
    while !results.contains_key("end") {
        let report = reports.recv_timeout(Duration::from_secs(120));
        let (name, report) = report.expect("the page didn't report");
        results.insert(name, report.replace(&port.to_string(), "PORT"));
    }
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    let in_other_origin: Vec<_> = other_reports.try_iter().collect();
    assert_eq!(in_other_origin, []);
    // A new address in a frame is asked for by the page that opens it, not by the one it replaces.
    let referrer = format!("http://localhost:PORT/scripts_for_frames?{other_port}");
    let expected = [
        ("page-to-own", "ran"),
        ("page-to-_self", "ran"),
        ("own-to-_parent", "ran"),
        ("own-to-_top", "ran"),
        ("shown", &referrer),
        ("linked", &referrer),
        ("hidden", ""),
        ("blank", "true"),
        ("located", "true,true"),
        ("end", "waited"),
    ]
    .map(|(name, report)| (name.to_owned(), report.to_owned()));
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn frames_find_others_of_their_origin_by_name() {
    let expected = [
        (
            "before",
            "SecurityError,same,twice,renamed,goes_near,goes_far,",
        ),
        ("after", "SecurityError,same,twice,renamed,"),
    ]
    .map(|(name, report)| (name.to_owned(), report.to_owned()));
    let expected = BTreeMap::from(expected);
    // The page around them is in another process, or in the same one with another origin.
    for (own, near, far) in [
        ("127.0.0.1", "127.0.0.1", "localhost"),
        ("localhost", "localhost", "127.0.0.1"),
    ] {
        let (port, _reports) = serve();
        let (own_port, reports) = serve();
        let temporary = temporary_folder("named");
        let servers = format!("{own}:{own_port},{near}:{port},{far}:{port}");
        let address = format!("http://localhost:{port}/named_frames?{servers}");
        let browser = Browser::open(&address, &temporary);
        let results = wait_for_reports(&reports, 2);
        drop(browser);
        let _ = std::fs::remove_dir_all(&temporary);
        assert_eq!(results, expected, "around {own}");
    }
}

#[test]
#[ignore = "opens a browser window"]
fn people_who_share_a_domain_do_not_share_cookies_or_origins() {
    let (port, reports) = serve();
    let temporary = temporary_folder("shared");
    let site = "someone.webflow.io";
    let hosts = temporary.join("hosts");
    std::fs::write(&hosts, format!("127.0.0.1 {site}")).unwrap();
    let address = format!("http://{site}:{port}/on_shared_domain");
    let browser = Browser::start(Browser::command(&address, &temporary).env("HOST_FILE", hosts));
    let results = wait_for_reports(&reports, 1);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    let expected = [(site.to_owned(), "own=a,refused".to_owned())];
    assert_eq!(results, BTreeMap::from(expected));
}

#[test]
#[ignore = "opens a browser window"]
fn a_site_gets_nothing_from_the_cache_of_another() {
    let (port, reports) = serve();
    let (server_port, requests) = serve();
    let temporary = temporary_folder("cache");
    let address = format!("http://localhost:{port}/with_private_answers?{server_port}");
    let browser = Browser::open(&address, &temporary);
    let results = wait_for_reports(&reports, 2);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);

    let requests: Vec<_> = requests.try_iter().map(|(_, request)| request).collect();
    let expected = [
        ("other", "account=sign+in&profile=undefined"),
        ("own", "loader=own"),
    ]
    .map(|(site, report)| (site.to_owned(), report.to_owned()));
    assert_eq!(results, BTreeMap::from(expected), "{requests:#?}");
    let expected = [
        "account same-site",
        "profile same-site",
        "page same-site",
        "account cross-site",
        "profile cross-site",
        "page cross-site",
        "loader cross-site",
        "loader same-site",
    ];
    assert_eq!(requests, expected);
}

#[test]
#[ignore = "opens a browser window"]
fn a_site_loads_from_its_own_cache() {
    let (port, reports) = serve();
    let temporary = temporary_folder("own-cache");
    let address = format!("http://localhost:{port}/for_site/first");
    let browser = Browser::open(&address, &temporary);
    let (mut requests, mut visits, mut end) = (Vec::new(), Vec::new(), None);
    while let Ok((name, report)) = reports.recv_timeout(Duration::from_secs(60)) {
        match name.as_str() {
            "asked" => requests.push(report),
            "visit" => visits.push(report),
            _ => {
                end = Some(report);
                break;
            }
        }
    }
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);

    let (first, second) = ("/for_site/first", "/for_site/second");
    assert_eq!(visits, [first, second, first, second], "{requests:#?}");
    assert_eq!(end.as_deref(), Some(second), "{requests:#?}");
    requests.sort();
    let expected = [
        // Loads that the site didn't start itself have stored answers of their own.
        "first cross-site",
        "first same-origin",
        "font same-origin",
        "in_worker same-origin",
        "page cross-site",
        "profile same-origin",
        "second same-origin",
    ];
    assert_eq!(requests, expected);
}

/// Opens a page, and returns the given number of reports.
fn open_and_report(path: &str, name: &str, count: usize) -> BTreeMap<String, String> {
    let (port, reports) = serve();
    let temporary = temporary_folder(name);
    let browser = Browser::open(&format!("http://localhost:{port}{path}"), &temporary);
    let results = wait_for_reports(&reports, count);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    results
}

/// The window gets to know about every change of the history.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_long_history_does_not_freeze_the_window() {
    // The first is a frame with longer addresses than the history takes.
    for (path, entries) in [("/around_long_history", "1"), ("/long_history?6e4", "46")] {
        let (port, reports) = serve();
        let temporary = temporary_folder("history");
        let address = format!("http://localhost:{port}{path}");
        let mut browser = Browser::open(&address, &temporary);
        let _ = browser.crashes();
        let report = wait_for_reports(&reports, 1);
        close_window(&browser);
        let start = Instant::now();
        while browser.0.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let closed_after = start.elapsed();
        drop(browser);
        let _ = std::fs::remove_dir_all(&temporary);
        assert!(
            closed_after < Duration::from_secs(10),
            "{path}: {closed_after:?}"
        );
        assert_eq!(report["history"], entries, "{path}");
    }
}

/// Like after a click on a link in another program.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_browser_that_runs_gets_the_addresses_of_the_next_ones() {
    let (port, server) = listen();
    let (sender, visits) = channel();
    handle_connections(server, move |mut connection| {
        let mut line = String::new();
        let mut reader = BufReader::new(connection.try_clone().unwrap());
        let _ = reader.read_line(&mut line);
        let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
        let page = format!("<title>page {path}</title>");
        let length = page.len();
        let _ = write!(
            connection,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{page}"
        );
        if path.len() == 2 {
            let _ = sender.send(path);
        }
    });
    let temporary = temporary_folder("next");
    let address = |name| format!("http://localhost:{port}/{name}");
    let first = Browser::open(&address("1"), &temporary);
    let titles = Titles::new(&first);
    let next = || visits.recv_timeout(Duration::from_secs(120)).unwrap();
    assert_eq!(next(), "/1");
    titles.wait_for(|title| title.contains("page /1"));

    let ends = |mut browser: Browser| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if let Some(status) = browser.0.try_wait().unwrap() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    assert!(ends(Browser::open(&address("2"), &temporary)));
    assert_eq!(next(), "/2");
    let seen = titles.wait_for(|title| title.contains("page /2"));
    assert!(seen.last().is_some_and(|title| title.contains("page /2")));

    // Once the window has closed, the next one stays.
    close_window(&first);
    assert!(ends(first));
    let third = Browser::open(&address("3"), &temporary);
    assert_eq!(next(), "/3");
    drop(third);
    let _ = std::fs::remove_dir_all(&temporary);
}

/// Does what the window's close button does.
#[cfg(target_os = "linux")]
fn close_window(browser: &Browser) {
    let (display, root) = browser.1.connect();
    close(&display, window_of(&display, root, browser.0.id()).unwrap());
}

#[cfg(target_os = "linux")]
fn close(display: &impl Connection, window: u32) {
    let [protocols, close] =
        [&b"WM_PROTOCOLS"[..], b"WM_DELETE_WINDOW"].map(|name| atom(display, name).unwrap());
    let event = ClientMessageEvent::new(32, window, protocols, [close, 0, 0, 0, 0]);
    display
        .send_event(false, window, EventMask::NO_EVENT, event)
        .unwrap()
        .check()
        .unwrap();
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_title_is_cleaned_before_it_reaches_the_system() {
    let (port, reports) = serve();
    let temporary = temporary_folder("title");
    let address = format!("http://localhost:{port}/odd_title");
    let mut browser = Browser::open(&address, &temporary);
    let titles = Titles::new(&browser);
    let opened = reports.recv_timeout(Duration::from_secs(120));
    let title = titles.wait_for(|title| title.contains("xxx"));
    let ended = browser.0.try_wait().unwrap();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert_eq!(ended, None, "the title ended the browser");
    assert!(opened.is_ok(), "the page didn't open");
    let title = title.last().unwrap();
    let start = format!("[localhost:{port}, not secure] (127.0.0.1) a b (31mc xxx");
    assert!(title.contains(&start), "{title}");
    assert!(title.chars().count() < 200, "{title}");
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_that_was_left_cannot_change_the_title() {
    let (port, titles) = titles_of("/late_titles", "new words");
    let expected = format!("[127.0.0.1:{port}, not secure] new words - RustyBrowser");
    assert_eq!(titles.last(), Some(&expected), "{titles:?}");
    assert!(has(&titles, "localhost", "old words"), "{titles:?}");
    assert!(!has(&titles, "127.0.0.1", "old words"), "{titles:?}");
    assert!(!has(&titles, "localhost", "new words"), "{titles:?}");
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn going_back_does_not_keep_the_title_of_the_other_page() {
    let (_, titles) = titles_of("/go_back_to", "last words");
    assert!(has(&titles, "localhost", "last words"), "{titles:?}");
    assert!(has(&titles, "127.0.0.1", "second words"), "{titles:?}");
    assert!(!has(&titles, "localhost", "second words"), "{titles:?}");
    // The title comes just before the address, and the window can draw in between.
    for pair in titles.windows(2) {
        if has(&pair[..1], "127.0.0.1", "first words") {
            assert!(has(&pair[1..], "localhost", "first words"), "{titles:?}");
        }
    }
}

/// Opens a page, and collects the window's titles until one has the last words. Also returns the
/// port of the server.
#[cfg(target_os = "linux")]
fn titles_of(path: &str, last_words: &str) -> (u16, Vec<String>) {
    let (port, _reports) = serve();
    let temporary = temporary_folder(&path[1..]);
    let address = format!("http://localhost:{port}{path}");
    let browser = Browser::open(&address, &temporary);
    let titles = Titles::new(&browser).wait_for(|title| title.contains(last_words));
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    (port, titles)
}

#[cfg(target_os = "linux")]
fn has(titles: &[String], site: &str, words: &str) -> bool {
    titles
        .iter()
        .any(|title| title.contains(site) && title.contains(words))
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn page_processes_get_little_from_the_browser_and_end_with_it() {
    let (port, reports) = serve();
    let temporary = temporary_folder("processes");
    let address = format!("http://localhost:{port}/opened");
    let mut browser = Browser::start(
        Browser::command(&address, &temporary)
            .env("PROBE_SECRET", "x")
            // What a page process has after it removed the other variables.
            .env("RUSTYBROWSER_CLEAN_ENVIRONMENT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    );
    let opened = reports.recv_timeout(Duration::from_secs(120));
    let log = std::fs::read_link(format!("/proc/{}/fd/2", browser.0.id())).unwrap();
    let look = |id: &String| {
        let link = |name: &str| std::fs::read_link(format!("/proc/{id}/{name}"));
        let environment = std::fs::read(format!("/proc/{id}/environ"))?;
        Ok((
            [link("fd/0")?, link("fd/1")?],
            link("fd/2")? == log,
            String::from_utf8_lossy(&environment).contains("PROBE_SECRET"),
            most_open_files(id),
        ))
    };
    // The process of the empty page before this one can end meanwhile.
    let end = Instant::now() + Duration::from_secs(20);
    let (children, details) = loop {
        let children = page_processes(&browser);
        let details: std::io::Result<Vec<_>> = children.iter().map(look).collect();
        match details {
            Ok(details) => break (children, details),
            Err(error) => assert!(Instant::now() < end, "{error}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let [most_of_browser, most_of_system] = most_open_files(&browser.0.id().to_string());
    // A stopped process can't do anything itself to end.
    for id in &children {
        send("-STOP", id);
    }
    browser.0.kill().unwrap();
    browser.0.wait().unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end && children.iter().any(|id| send("-0", id)) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let still_there: Vec<_> = children.iter().filter(|id| send("-KILL", id)).collect();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);

    assert!(opened.is_ok(), "the page didn't open");
    assert!(!details.is_empty(), "there was no page process");
    // One page can make the browser open about 30,000.
    assert!(most_of_browser >= most_of_system.min(40_000));
    for (input_and_output, has_log, has_secret, most_open_files) in details {
        assert!(most_open_files[1] <= 8192, "{most_open_files:?}");
        assert_eq!(
            input_and_output,
            ["/dev/null", "/dev/null"].map(PathBuf::from)
        );
        assert!(!has_log, "it can change the log of the browser");
        assert!(!has_secret, "it can see the environment of the browser");
    }
    assert!(still_there.is_empty(), "{still_there:?} didn't end");
}

/// How many it can have, and how many the system would allow.
#[cfg(target_os = "linux")]
fn most_open_files(process: &str) -> [usize; 2] {
    let limits = std::fs::read_to_string(format!("/proc/{process}/limits")).unwrap();
    let (_, limits) = limits.split_once("Max open files").unwrap();
    let mut limits = limits.split_whitespace();
    [(); 2].map(|()| limits.next().unwrap().parse().unwrap())
}

/// Whether the signal reached the process.
#[cfg(target_os = "linux")]
fn send(signal: &str, process: &str) -> bool {
    Command::new("kill")
        .args([signal, process])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Copies of all files and channels that a process has open.
#[cfg(target_os = "linux")]
fn open_files(process: &str) -> Vec<OwnedFd> {
    let id: libc::pid_t = process.parse().unwrap();
    // SAFETY: the calls get no pointers, and nothing else owns what they return.
    unsafe {
        let process = OwnedFd::from_raw_fd(libc::syscall(libc::SYS_pidfd_open, id, 0) as _);
        let files: Vec<_> = (0..1024)
            .map(|file| libc::syscall(libc::SYS_pidfd_getfd, process.as_raw_fd(), file, 0))
            .filter(|&copy| copy >= 0)
            .map(|copy| OwnedFd::from_raw_fd(copy as _))
            .collect();
        assert!(!files.is_empty(), "{}", std::io::Error::last_os_error());
        files
    }
}

/// Collects the titles that a program's window has, one after the other.
#[cfg(target_os = "linux")]
struct Titles(Receiver<String>);

#[cfg(target_os = "linux")]
impl Titles {
    fn new(browser: &Browser) -> Self {
        let (sender, titles) = channel();
        let (display, root) = browser.1.connect();
        let process = browser.0.id();
        std::thread::spawn(move || {
            let mut last = String::new();
            loop {
                std::thread::sleep(Duration::from_millis(2));
                let Some(title) = title_of_window(&display, root, process) else {
                    continue;
                };
                if title != last {
                    last.clone_from(&title);
                    if sender.send(title).is_err() {
                        return;
                    }
                }
            }
        });
        Self(titles)
    }

    /// All titles until the one that is waited for, or until it takes too long.
    fn wait_for(&self, is_last: impl Fn(&str) -> bool) -> Vec<String> {
        let mut seen = Vec::new();
        while let Ok(title) = self.0.recv_timeout(Duration::from_secs(60)) {
            let done = is_last(&title);
            seen.push(title);
            if done {
                break;
            }
        }
        seen
    }
}

#[cfg(target_os = "linux")]
fn atom(display: &impl Connection, name: &[u8]) -> Option<u32> {
    let reply = display.intern_atom(false, name).ok()?.reply().ok()?;
    Some(reply.atom)
}

#[cfg(target_os = "linux")]
fn property(display: &impl Connection, window: u32, name: u32) -> Option<GetPropertyReply> {
    let request = display.get_property(false, window, name, AtomEnum::ANY, 0, 10_000);
    request.ok()?.reply().ok()
}

#[cfg(target_os = "linux")]
fn windows_of(display: &impl Connection, root: u32, process: u32) -> Option<Vec<u32>> {
    let process_id = atom(display, b"_NET_WM_PID")?;
    let mut windows = display.query_tree(root).ok()?.reply().ok()?.children;
    windows.retain(|window| {
        property(display, *window, process_id).and_then(|id| id.value32()?.next()) == Some(process)
    });
    Some(windows)
}

#[cfg(target_os = "linux")]
fn window_of(display: &impl Connection, root: u32, process: u32) -> Option<u32> {
    windows_of(display, root, process)?.first().copied()
}

#[cfg(target_os = "linux")]
fn title_of_window(display: &impl Connection, root: u32, process: u32) -> Option<String> {
    title_in(display, window_of(display, root, process)?)
}

#[cfg(target_os = "linux")]
fn title_in(display: &impl Connection, window: u32) -> Option<String> {
    String::from_utf8(property(display, window, atom(display, b"_NET_WM_NAME")?)?.value).ok()
}

/// What the server of [`follow_steps`] answers when a page is asked for.
#[derive(Clone, Copy)]
enum Step {
    /// A page that runs this once it has loaded.
    Page(&'static str),
    /// The same, but in a sandbox, like sites do with files from other people. It has the address of
    /// its site, but not its origin.
    Sandboxed(&'static str),
    /// Sends the browser on to another address.
    Moved(&'static str),
    /// Says that there is nothing to show, so the page before stays.
    Nothing,
    /// A page that comes after ten seconds.
    Late(&'static str),
}

/// Opens `/page/first` and gives each page that the browser asks for the next step, whatever its
/// address is. Returns what the pages `say`, each time with the number of its step. The steps have
/// `FIRST` for the origin of the first page, and `OTHER` for another one of the same site or of
/// another site.
fn follow_steps(
    name: &str,
    other_host: &str,
    in_frame: bool,
    steps: &[Step],
    count: usize,
) -> Vec<String> {
    let servers = [(); 2].map(|()| listen());
    let [first, other] = [0, 1].map(|i| servers[i].0);
    let origins = [
        ("FIRST", format!("http://localhost:{first}")),
        ("OTHER", format!("http://{other_host}:{other}")),
    ];
    let address = if in_frame { "around" } else { "page/first" };
    let address = format!("{}/{address}", origins[0].1);
    let names = origins.clone();
    let with_origins = move |text: String| {
        let replace = |text: String, (name, origin): &(&str, String)| text.replace(name, origin);
        origins.iter().fold(text, replace)
    };
    let steps = Arc::new(Mutex::new((1..).zip(steps.to_vec()).collect::<Vec<_>>()));
    let (sender, reports) = channel();
    for (_, server) in servers {
        let (steps, sender) = (steps.clone(), sender.clone());
        let with_origins = with_origins.clone();
        handle_connections(server, move |mut connection| {
            let mut reader = BufReader::new(connection.try_clone().unwrap());
            let lines = reader.by_ref().lines();
            let headers: Vec<_> = lines
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty())
                .collect();
            // Like real servers, wait for all of a form.
            let length = headers.iter().find_map(|line| {
                let (name, value) = line.split_once(": ")?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.parse().unwrap())
            });
            let _ = reader.read_exact(&mut vec![0; length.unwrap_or(0)]);
            let path = headers.first().and_then(|line| line.split(' ').nth(1));
            let (mut status, mut body) = ("200 OK".to_owned(), String::new());
            match path {
                Some("/around") => body = r#"<iframe src="/page/first"></iframe>"#.into(),
                Some(path) if path.starts_with("/page/") => {
                    let mut steps = steps.lock().unwrap();
                    if steps.is_empty() {
                        let _ = sender.send(format!("asked for {path} too"));
                    } else {
                        let (number, step) = steps.remove(0);
                        if let Step::Sandboxed(_) = step {
                            status += "\r\nContent-Security-Policy: sandbox allow-scripts";
                        }
                        if let Step::Late(_) = step {
                            std::thread::sleep(Duration::from_secs(10));
                        }
                        match step {
                            Step::Nothing => status = "204 No Content".into(),
                            Step::Page(script) | Step::Sandboxed(script) | Step::Late(script) => {
                                body = STEP
                                    .replace("NUMBER", &number.to_string())
                                    .replace("SCRIPT", script)
                                    .replace("CRASH", CRASH);
                            }
                            Step::Moved(to) => {
                                status = format!("302 Found\r\nLocation: {to}");
                            }
                        }
                    }
                }
                Some("/nothing") => {
                    std::thread::sleep(Duration::from_secs(3));
                    status = "204 No Content".into();
                }
                Some(path) => {
                    if let Some(said) = path.strip_prefix("/say?") {
                        let _ = sender.send(said.to_owned());
                    }
                }
                // Browsers may open a connection and not use it.
                None => return,
            }
            let (status, body) = (with_origins(status), with_origins(body));
            let _ = write!(
                connection,
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nCache-Control: no-store\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
    }

    let temporary = temporary_folder(name);
    let browser = Browser::open(&address, &temporary);
    let mut said = Vec::new();
    while said.len() < count
        && let Ok(text) = reports.recv_timeout(Duration::from_secs(120))
    {
        let replace = |text: String, (name, origin): &(&str, String)| text.replace(origin, name);
        said.push(names.iter().fold(text, replace));
    }
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    said
}

/// Says its number, its address, the number of entries in the history, and its state. The part after
/// `#` wouldn't reach the server.
const STEP: &str = r#"<!DOCTYPE html>
<body><script>
const next = name => new Promise(done => addEventListener(name, done, { once: true }));
const wait = time => new Promise(done => setTimeout(done, time));
const until = async address => { while (!location.href.endsWith(address)) await wait(10); };
const say = () => fetch(`FIRST/say?NUMBER,${location.href.replace('#', '~')},${history.length},${history.state}`,
    { mode: "no-cors" });
// An address that is set before the page has loaded doesn't get an entry of its own.
onload = () => setTimeout(async () => { SCRIPT });
</script>"#;

/// Goes back, and says its address again if it is still there long after that. The wait has to be
/// longer than the slowest machine needs for a page.
const SAY_AND_GO_BACK: Step = Step::Page(GO_BACK);
const GO_BACK: &str = "await say(); history.back(); await wait(60000); say();";
const SAY: Step = Step::Page("say()");

/// Checks steps with another origin of the same site and with another site, on their own and in a
/// frame.
fn check_steps(name: &str, steps: &[Step], expected: &[&str]) {
    for other_host in ["localhost", "127.0.0.1"] {
        for in_frame in [false, true] {
            let said = follow_steps(name, other_host, in_frame, steps, expected.len());
            assert_eq!(
                said, expected,
                "{name}, {other_host}, in a frame: {in_frame}"
            );
        }
    }
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_does_not_get_the_history_of_the_one_it_replaces() {
    // Going back loads the first page again, at its first address.
    let expected = ["2,OTHER/page/second,2,null", "3,FIRST/page/first,2,null"];
    let with_hash = "location.hash = 'part'; await next('hashchange');
         location.replace('OTHER/page/second');";
    let with_state = "history.pushState('private', '', '/page/private');
         location.replace('OTHER/page/second');";
    for (name, first) in [("hash", with_hash), ("state", with_state)] {
        check_steps(name, &[Step::Page(first), SAY_AND_GO_BACK, SAY], &expected);
    }

    // The page is replaced between two of its addresses, so it's on both sides of the new one.
    let first = "history.pushState(1, '', '/page/1'); history.pushState(2, '', '/page/2');
         history.back(); await next('popstate'); location.replace('OTHER/page/second');";
    let second = "await say(); onpageshow = async () => { await say(); history.forward(); };
         history.back(); await wait(60000); say();";
    let back = "await say(); history.forward();";
    let steps = [Step::Page(first), Step::Page(second), Step::Page(back), SAY];
    let expected = [
        "2,OTHER/page/second,3,null",
        "3,FIRST/page/first,3,null",
        "2,OTHER/page/second,3,null",
        "4,FIRST/page/2,3,null",
    ];
    check_steps("middle", &steps, &expected);
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_that_moved_does_not_pass_its_history_on() {
    // The server sends the browser on when the page is loaded again.
    let moved = Step::Moved("OTHER/page/second");
    let first = "location.hash = 'part'; await next('hashchange'); location.reload();";
    let steps = [Step::Page(first), moved, SAY_AND_GO_BACK, SAY];
    let expected = [
        "3,OTHER/page/second~part,2,null",
        "4,FIRST/page/first,2,null",
    ];
    check_steps("reloaded", &steps, &expected);

    // The same when someone goes back to a page that was closed.
    let first = "onbeforeunload = () => {}; location.hash = 'part'; await next('hashchange');
         location = '/page/next';";
    let steps = [
        Step::Page(first),
        SAY_AND_GO_BACK,
        moved,
        SAY_AND_GO_BACK,
        SAY,
    ];
    let expected = [
        "2,FIRST/page/next,3,null",
        "4,OTHER/page/second~part,3,null",
        "5,FIRST/page/first,3,null",
    ];
    check_steps("back", &steps, &expected);
}

#[test]
#[ignore = "opens a browser window"]
fn a_step_that_leads_nowhere_keeps_the_history() {
    // The first page has nothing to show when someone goes back to it, so the third one stays.
    let steps = [
        Step::Page("onbeforeunload = () => {}; location = '/page/second'"),
        Step::Page("location = '/page/third'"),
        Step::Page("history.go(-2); await wait(3000); location = '/page/fourth'"),
        Step::Nothing,
        SAY,
    ];
    let said = follow_steps("nowhere", "localhost", false, &steps, 1);
    assert_eq!(said, ["5,FIRST/page/fourth,4,null"]);

    // The steps that waited for it are forgotten. Otherwise there'd be too many for another one.
    let steps = [
        Step::Page("onbeforeunload = () => {}; location = '/page/second'"),
        Step::Page(
            "onpageshow = async () => { await wait(2000); say(); }; location = '/page/third'",
        ),
        Step::Page(
            "history.go(-2); for (let i = 0; i < 60; i++) history.back();
             await wait(3000); history.back()",
        ),
        Step::Nothing,
        SAY,
    ];
    let said = follow_steps("nowhere-twice", "localhost", false, &steps, 1);
    assert_eq!(said, ["2,FIRST/page/second,3,null"]);

    // A frame of the page that someone leaves has nothing to show either.
    let steps = [
        Step::Page("onbeforeunload = () => {}; location = '/page/second'"),
        Step::Page(
            "const frame = document.createElement('iframe'); document.body.append(frame);
             history.back(); await wait(500); frame.src = '/nothing'",
        ),
        Step::Late("say()"),
    ];
    let said = follow_steps("nothing-in-a-frame", "localhost", false, &steps, 1);
    assert_eq!(said, ["3,FIRST/page/first,2,null"]);

    // The page that someone leaves crashes before the other one comes.
    let steps = [
        Step::Page("onbeforeunload = () => {}; location = 'OTHER/page/second'"),
        Step::Page("await wait(1000); history.back(); await wait(500); CRASH"),
        Step::Late("say()"),
    ];
    let said = follow_steps("crash-on-leaving", "127.0.0.1", false, &steps, 1);
    assert_eq!(said, ["3,FIRST/page/first,2,null"]);
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_that_is_not_kept_opens_again_after_a_quick_return() {
    // It's still busy with its end when someone is back already.
    let first = "onbeforeunload = () => {};
         onpagehide = () => { const end = Date.now() + 2000; while (Date.now() < end); };
         location = 'OTHER/page/second';";
    let steps = [
        Step::Page(first),
        Step::Page("onpageshow = say; history.back()"),
        Step::Page("await say(); history.forward()"),
    ];
    let expected = ["3,FIRST/page/first,2,null", "2,OTHER/page/second,2,null"];
    for in_frame in [false, true] {
        let said = follow_steps("quick-return", "127.0.0.1", in_frame, &steps, 2);
        assert_eq!(said, expected, "in a frame: {in_frame}");
    }

    let in_frame = "onbeforeunload = () => {};
         onpagehide = () => { const end = Date.now() + 2000; while (Date.now() < end); };
         location = 'FIRST/page/second';";
    // The frame loads something else at that moment, but that has nothing to show.
    let steps = [
        Step::Page(
            "const frame = document.createElement('iframe'); frame.src = 'OTHER/page/frame';
             onmessage = async () => {
                 history.back(); await wait(500); frame.src = '/nothing';
             };
             document.body.append(frame);",
        ),
        Step::Page(in_frame),
        Step::Page("parent.postMessage('', '*')"),
        SAY,
    ];
    let said = follow_steps("return-to-nothing", "127.0.0.1", false, &steps, 1);
    assert_eq!(said, ["4,OTHER/page/frame,2,null"]);

    // The page around the frame isn't shown at that moment.
    let steps = [
        Step::Page(
            "onpageshow = async () => { await wait(3000); history.forward(); };
             location = '/page/around';",
        ),
        Step::Page(
            "const frame = document.createElement('iframe'); frame.src = 'OTHER/page/frame';
             document.body.append(frame);",
        ),
        Step::Page(in_frame),
        Step::Page("history.go(-2)"),
        SAY,
    ];
    let said = follow_steps("return-around", "127.0.0.1", false, &steps, 1);
    assert_eq!(said, ["5,OTHER/page/frame,3,null"]);

    // The step back to it leads the frame to its other page, which is still there.
    let steps = [
        Step::Page(
            "onpageshow = async () => { await wait(3000); history.go(2); };
             location = '/page/around';",
        ),
        Step::Page(
            "const frame = document.createElement('iframe'); frame.src = 'OTHER/page/frame';
             document.body.append(frame);",
        ),
        Step::Page(in_frame),
        Step::Page("onpageshow = async () => { await wait(3000); say(); }; history.go(-2)"),
    ];
    let said = follow_steps("return-to-other", "127.0.0.1", false, &steps, 1);
    assert_eq!(said, ["4,FIRST/page/second,3,null"]);

    // The frame's page is gone already when the step away leads the frame to it.
    let around = "const frame = document.createElement('iframe'); frame.src = 'OTHER/page/frame';
         document.body.append(frame);";
    let steps = [
        Step::Page(
            "onpageshow = async () => { await wait(3000); history.forward(); };
             location = '/page/around';",
        ),
        Step::Page(around),
        Step::Page(in_frame),
        Step::Page("await wait(3000); history.go(-2)"),
        // This one comes while the page around it isn't shown.
        Step::Page(""),
        SAY,
    ];
    let said = follow_steps("return-to-gone", "127.0.0.1", false, &steps, 1);
    assert_eq!(said, ["6,OTHER/page/frame,3,null"]);

    // It's still loading when another step leads the frame to its other page.
    let steps = [
        Step::Page(
            "onpageshow = async () => { await wait(3000); history.go(2); };
             location = '/page/around';",
        ),
        Step::Page(around),
        Step::Page(in_frame),
        Step::Page("await wait(3000); history.go(-2); await wait(12000); say()"),
        Step::Late(""),
    ];
    let said = follow_steps("return-before-load", "127.0.0.1", false, &steps, 1);
    assert_eq!(said, ["4,FIRST/page/second,3,null"]);
}

#[test]
#[ignore = "opens a browser window"]
fn a_sandboxed_page_shares_no_history_with_its_site() {
    // Each page has the address that the first one has made up. Going back once more must load the
    // first one again, and not tell the page in between about its other entry.
    let add = "history.pushState('private', '', '/page/1'); history.pushState(2, '', '/page/2');
         onbeforeunload = () => {}; location = '/page/next';";
    let expected = [
        "2,FIRST/page/next,4,null",
        "3,FIRST/page/2,4,null",
        "4,FIRST/page/1,4,null",
    ];
    let reload = "history.pushState('private', '', '/page/1'); location.reload();";
    let expected_after_reload = ["2,FIRST/page/1,2,null", "3,FIRST/page/first,2,null"];
    let [page, sandboxed]: [fn(_) -> _; 2] = [Step::Page, Step::Sandboxed];
    for (name, from, to) in [
        ("from-sandbox", sandboxed, page),
        ("to-sandbox", page, sandboxed),
        ("two-sandboxes", sandboxed, sandboxed),
    ] {
        for in_frame in [false, true] {
            let steps = [from(add), SAY_AND_GO_BACK, to(GO_BACK), SAY];
            let said = follow_steps(name, "localhost", in_frame, &steps, 3);
            assert_eq!(said, expected, "{name}, in a frame: {in_frame}");
            let steps = [from(reload), to(GO_BACK), SAY];
            let said = follow_steps(name, "localhost", in_frame, &steps, 2);
            assert_eq!(
                said, expected_after_reload,
                "{name}, in a frame: {in_frame}"
            );
        }
    }

    // Here the page around the frame puts it into the sandbox, and not the server.
    let around = "const frame = document.createElement('iframe'); frame.src = '/page/frame';
         frame.setAttribute('sandbox', 'allow-scripts'); document.body.append(frame);";
    let steps = [around, reload, GO_BACK, "say()"].map(Step::Page);
    let said = follow_steps("sandboxed-frame", "localhost", false, &steps, 2);
    assert_eq!(said, ["3,FIRST/page/1,2,null", "4,FIRST/page/frame,2,null"]);
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_keeps_its_own_history() {
    // Reloads itself, goes through its addresses, and is closed before someone goes back to it.
    let first = "history.pushState('one', '', '/page/1'); location.hash = 'part';
         await next('hashchange'); location.reload();";
    let through_addresses = "await say();
         history.back(); await until('/page/1'); await say();
         history.back(); await until('/page/first'); await say();
         history.forward(); await until('/page/1'); await say();
         history.replaceState('changed', '', '/page/changed'); await say();
         onbeforeunload = () => {}; location = '/page/next';";
    let next = "await say(); history.back(); await wait(60000); say();";
    let again = "await say(); history.back(); await until('/page/first'); await say();
         history.forward(); await until('/page/changed'); await say();";
    let steps = [first, through_addresses, next, again].map(Step::Page);
    let expected = [
        "2,FIRST/page/1~part,3,null",
        "2,FIRST/page/1,3,null",
        "2,FIRST/page/first,3,null",
        "2,FIRST/page/1,3,one",
        "2,FIRST/page/changed,3,changed",
        "3,FIRST/page/next,3,null",
        "4,FIRST/page/changed,3,null",
        "4,FIRST/page/first,3,null",
        "4,FIRST/page/changed,3,changed",
    ];
    check_steps("own", &steps, &expected);
}

#[test]
#[ignore = "opens a browser window"]
fn going_back_to_a_sent_form_does_not_send_it_again() {
    let form = "const form = document.createElement('form'); form.method = 'POST';
         form.action = '/page/sent'; form.innerHTML = '<input name=amount value=100>';
         document.body.append(form); form.submit();";
    let replaced = "location.hash = 'part'; await next('hashchange');
         location.replace('/page/done');";
    let left = "onbeforeunload = () => {}; location = '/page/done';";
    for (name, sent) in [("replaced", replaced), ("left", left)] {
        let steps = [form, sent].map(Step::Page);
        let steps = [&steps[..], &[SAY_AND_GO_BACK, SAY]].concat();
        let expected = ["3,FIRST/page/done,3,null", "4,FIRST/page/sent,3,null"];
        let said = follow_steps(name, "localhost", false, &steps, 2);
        assert_eq!(said, expected, "{name}");
    }
}

#[test]
#[ignore = "opens a browser window"]
fn going_back_from_a_crash_page_loads_the_page_again() {
    let around = "const frame = document.createElement('iframe'); frame.src = 'OTHER/page/frame';
         document.body.append(frame); await next('message');
         // The next page in the frame is the crash page.
         frame.onload = () => { frame.onload = null; history.back(); };";
    let frame = "history.pushState(1, '', '/page/1'); parent.postMessage('', '*'); CRASH";
    let steps = [Step::Page(around), Step::Page(frame), SAY];
    let expected = ["3,OTHER/page/frame,2,null"];
    assert_eq!(
        follow_steps("crash", "127.0.0.1", false, &steps, 1),
        expected
    );
}

#[test]
#[ignore = "opens a browser window"]
fn frames_take_their_history_along_when_their_page_is_replaced() {
    let first = "onpageshow = say; location = '/page/second';";
    let second = "const frame = document.createElement('iframe'); frame.src = 'OTHER/page/frame';
         document.body.append(frame); await next('message'); await say();
         location.replace('/page/last');";
    let frame = "location.hash = 'part'; await next('hashchange'); parent.postMessage('', '*');";
    let steps = [
        Step::Page(first),
        Step::Page(second),
        Step::Page(frame),
        SAY_AND_GO_BACK,
    ];
    let expected = [
        "2,FIRST/page/second,3,null",
        "4,FIRST/page/last,2,null",
        "1,FIRST/page/first,2,null",
    ];
    assert_eq!(
        follow_steps("moving-frames", "127.0.0.1", false, &steps, expected.len()),
        expected
    );
}

/// Starts a web server. Returns its port and what pages report to it.
fn serve() -> (u16, Receiver<(String, String)>) {
    let (port, server) = listen();
    let (sender, reports) = channel();
    handle_connections(server, move |connection| answer(connection, port, &sender));
    (port, reports)
}

/// Listens at all addresses of `localhost`, and returns the port. Windows takes a while to tell
/// that nobody listens at one of them, and some tests can't wait that long.
fn listen() -> (u16, Vec<TcpListener>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let other = TcpListener::bind(("::1", port)).ok();
    (port, [server].into_iter().chain(other).collect())
}

/// Handles each connection on a thread of its own.
fn handle_connections(
    servers: Vec<TcpListener>,
    handle: impl Fn(TcpStream) + Clone + Send + 'static,
) {
    for server in servers {
        let handle = handle.clone();
        std::thread::spawn(move || {
            for connection in server.incoming() {
                let handle = handle.clone();
                std::thread::spawn(move || handle(connection.unwrap()));
            }
        });
    }
}

/// Several tests may use the same `name` at the same time.
fn temporary_folder(name: &str) -> PathBuf {
    static NUMBER: AtomicUsize = AtomicUsize::new(0);
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    let name = format!("rustybrowser-{}-{number}-{name}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    std::fs::create_dir(&folder).unwrap();
    folder
}

fn wait_for_reports(
    reports: &Receiver<(String, String)>,
    count: usize,
) -> BTreeMap<String, String> {
    let mut results = BTreeMap::new();
    while results.len() < count {
        match reports.recv_timeout(Duration::from_secs(300)) {
            Ok((site, report)) => results.insert(site, report),
            Err(_) => break,
        };
    }
    results
}

fn answer(mut connection: TcpStream, port: u16, reports: &Sender<(String, String)>) {
    let mut reader = BufReader::new(connection.try_clone().unwrap());
    let mut lines = reader.by_ref().lines();
    // Browsers may open a connection and not use it.
    let Some(Ok(request)) = lines.next() else {
        return;
    };
    // Read all headers: closing with unread data would cut the answer off.
    let headers: String = lines
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .map(|line| line.to_lowercase() + "\n")
        .collect();

    let path = request.split(' ').nth(1).unwrap_or_default();
    let other_site = if headers.contains("host: localhost") {
        format!("127.0.0.1:{port}")
    } else {
        format!("localhost:{port}")
    };
    if path == "/loop" {
        let _ = write!(
            connection,
            "HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    if path == "/moved_to_ad" {
        let _ = write!(
            connection,
            "HTTP/1.1 302 Found\r\nLocation: /x-ad-sidebar.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    if let Some(name) = path.strip_prefix("/moved") {
        let _ = write!(
            connection,
            "HTTP/1.1 302 Found\r\nLocation: http://{other_site}/{name}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }

    if path == "/refreshed" {
        // The browser says this when it asks for a new answer.
        let answer = if headers.contains("cache-control: max-age=0") {
            format!("302 Found\r\nLocation: http://{other_site}/by_cookie?refreshed")
        } else {
            "200 OK\r\nCache-Control: max-age=0, stale-while-revalidate=600".to_owned()
        };
        let _ = write!(
            connection,
            "HTTP/1.1 {answer}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    if let Some(name) = path.strip_prefix("/for_site/") {
        return answer_for_site(connection, &request, name, &headers, &other_site, reports);
    }
    if path.starts_with("/by_cookie") {
        return answer_by_cookie(connection, &request, path, &headers, reports);
    }

    if path == "/much" {
        let head = "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n";
        let _ = connection.write_all(head.as_bytes());
        // Two GB, but only a few MB on their way here.
        let mut body = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        let mut add_16_mb = || {
            body.write_all(&vec![0; 16 << 20]).unwrap();
            body.flush().unwrap();
            std::mem::take(body.get_mut())
        };
        let _ = connection.write_all(&add_16_mb());
        // The same again, as often as needed.
        let part = add_16_mb();
        let _ = (1..128).try_for_each(|_| connection.write_all(&part));
        return;
    }
    if let Some(name) = path.strip_prefix("/body?") {
        return count_body(connection, reader, name, &headers, reports);
    }

    // What a form sends goes to `/sent`, to another address of that site, and on to the next site.
    let next = match path {
        "/sent" => Some((307, "/again".to_owned())),
        "/again" => Some((303, "/done".to_owned())),
        "/done" => Some((307, format!("http://{other_site}/elsewhere"))),
        "/elsewhere" => Some((204, String::new())),
        _ => None,
    };
    if let Some((status, location)) = next {
        let header = |name: &str| {
            headers
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
                .unwrap_or_default()
        };
        let mut sent = vec![0; header("content-length").parse().unwrap_or(0)];
        reader.read_exact(&mut sent).unwrap();
        let method = request.split(' ').next().unwrap_or_default();
        let referrer = header("referer").replace(&port.to_string(), "PORT");
        let sent = String::from_utf8_lossy(&sent);
        let _ = reports.send((path[1..].to_owned(), format!("{method} {referrer} {sent}")));
        let _ = write!(
            connection,
            "HTTP/1.1 {status} Next\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }

    let mut body = String::new();
    let mut content_type = "text/html";
    if path == "/image.svg" {
        content_type = "image/svg+xml";
        body = r#"<svg xmlns="http://www.w3.org/2000/svg" width="7" height="7"/>"#.to_owned();
    }
    if path == "/" || path == "/frame" {
        let sum = (0..3_000_000u64).fold(0, |sum, i| (sum + i * 7) % 1_000_003);
        body = PAGE
            .replace("EXPECTED_SUM", &sum.to_string())
            .replace("OTHER_SITE", &other_site);
    }
    if path == "/" {
        body += "<iframe src=\"/movedframe\"></iframe>";
    }
    if path == "/with_ads" {
        body = PAGE_WITH_ADS.to_owned();
    }
    if ["/ad_right.html", "/x-ad-sidebar.png"].contains(&path) {
        let _ = reports.send(("ad".to_owned(), path.to_owned()));
    }
    if path == "/with_frames" {
        body = PAGE_WITH_FRAMES.replace("OTHER_SITE", &other_site);
    }
    if path == "/in_frame" {
        body = PAGE_IN_FRAME.replace("OTHER_SITE", &other_site);
    }
    if path == "/around_crash" {
        body = PAGE_AROUND_CRASH.replace("OTHER_SITE", &other_site);
    }
    #[cfg(target_os = "linux")]
    if path == "/around_long_history" {
        body = format!("<iframe src=\"http://{other_site}/long_history?2e6\"></iframe>");
    }
    #[cfg(target_os = "linux")]
    if let Some(size) = path.strip_prefix("/long_history?") {
        let changed = if size == "2e6" {
            "\"#\" + i"
        } else {
            "\"#\" + i + \"x\".repeat(SIZE)"
        };
        body = PAGE_WITH_LONG_HISTORY
            .replace("CHANGED", changed)
            .replace("SIZE", size);
    }
    #[cfg(target_os = "linux")]
    if path == "/around_stopped" {
        body = PAGE_AROUND_STOPPED.replace("OTHER_SITE", &other_site);
    }
    #[cfg(target_os = "linux")]
    if path == "/around_busy" {
        body = PAGE_AROUND_BUSY.replace("OTHER_SITE", &other_site);
    }
    if path == "/around_quick" || path == "/around_quick_own" {
        let own_load = "frame.src = 'http://OTHER_SITE/opened_by_page'";
        let then = if path.ends_with("own") { own_load } else { "" };
        body = PAGE_AROUND_QUICK_LOADS
            .replace("THEN", then)
            .replace("OTHER_SITE", &other_site);
    }
    if path == "/quick" {
        body = QUICK_LOADS.to_owned();
    }
    for (page, first, second) in [
        ("/two_at_once", "/first", "/opened"),
        ("/one_and_refused", "/opened", "about:config"),
    ] {
        if path == page {
            let go = format!("location = '{first}'; location = '{second}'");
            body = format!("<body><script>onload = () => setTimeout(() => {{ {go} }})</script>");
        }
    }
    if path == "/around_sandbox" {
        body = PAGE_AROUND_SANDBOX.replace("OTHER_SITE", &other_site);
    }
    if path == "/sandboxed" {
        body = SANDBOXED.to_owned();
    }
    if path.starts_with("/says") {
        body = SAYS.to_owned();
    }
    if path == "/script" {
        body = SCRIPT.to_owned();
    }
    if path == "/form" {
        body = format!(
            "<form method=post action=\"http://{other_site}/sent\"><input name=name value=value></form>\
             <script>document.forms[0].submit()</script>"
        );
    }
    if path == "/crash_when_told" {
        body = format!("<body><script>onmessage = () => {{ {CRASH} }}</script>");
    }
    if path == "/around_files" {
        body = PAGE_AROUND_FILES.replace("OTHER_SITE", &other_site);
    }
    if path == "/around_letter?private" {
        body = PAGE_AROUND_LETTER.replace("OTHER_SITE", &other_site);
    }
    if path == "/letter" {
        body = LETTER.to_owned();
    }
    if let Some(other_port) = path.strip_prefix("/scripts_for_frames?") {
        body = PAGE_WITH_SCRIPTS_FOR_FRAMES.replace("OTHER_PORT", other_port);
    }
    if path == "/script_for_parent" {
        body = SCRIPT_FOR_PARENT.to_owned();
    }
    if let Some(servers) = path.strip_prefix("/named_frames?") {
        body = PAGE_WITH_NAMED_FRAMES.to_owned();
        for (name, server) in ["OWN", "NEAR", "FAR"].iter().zip(servers.split(',')) {
            body = body.replace(name, &format!("http://{server}"));
        }
    }
    if path == "/named" || path.starts_with("/named?") {
        body = NAMED.to_owned();
    }
    if path == "/asks_for_names" {
        body = ASKS_FOR_NAMES.to_owned();
    }
    if path.starts_with("/says_referrer?") {
        body = "<body><script>fetch('/report/' + location.search.slice(1) + '?' + document.referrer)</script>"
            .to_owned();
    }
    if path == "/around_loop" {
        body = r#"<iframe src="/loop"></iframe><script>
            onload = () => fetch("/report/" + location.hostname + "?loaded");
            </script>"#
            .to_owned();
    }
    let mut more_headers = "";
    if path.starts_with("/file") {
        body = r#"<body><script>fetch("/report/file?" + location.search.slice(1))</script>"#
            .to_owned();
        if path == "/file?saved" {
            more_headers = "Content-Disposition: attachment; filename=a.html\r\n";
        } else if path == "/file?text" {
            content_type = r#"text/plain; name="a\"b.txt""#;
        } else {
            content_type = "unknown/unknown";
            more_headers = "X-Content-Type-Options: nosniff\r\n";
        }
    }
    let report = r#"fetch("/report/" + location.hostname + "?opened")"#;
    if path == "/opened_by_page" {
        body = format!("<body><script>{}</script>", report.replace("opened", "own"));
    }
    if path == "/opened" {
        body = format!("<body><script>{report}</script>");
    }
    if path == "/busy" {
        // The page around it waits until this one has loaded.
        body = format!(
            "<body><script>
            onload = () => setTimeout(() => {report}.then(() => {{ for (;;); }}));
            </script>"
        );
    }
    if path == "/kept" {
        body = format!("<body><script>{KEPT_BY_THE_BROWSER}</script>");
    }
    if path == "/too_much_waiting" {
        body = format!("<body><script>{PAGE_WITH_TOO_MUCH_WAITING}</script>");
    }
    if let Some(time) = path.strip_prefix("/around_port?") {
        let (time, how) = time.split_once('&').unwrap_or((time, ""));
        body = PAGE_AROUND_PORT
            .replace("OTHER_SITE", &other_site)
            .replace("HOW", how)
            .replace("TIME", time);
    }
    if path.starts_with("/sends_port_back?") {
        body = format!("<body><script>{SENDS_PORT_BACK}</script>");
    }
    if path.starts_with("/port_back?") {
        let script = PAGE_WITH_PORT_BACK.replace("OTHER_SITE", &other_site);
        body = format!("<body><script>{script}</script>");
    }
    if path.starts_with("/quick_ports?") {
        body = format!("<body><script>{PAGE_WITH_QUICK_PORTS}</script>");
    }
    if path == "/lost_port" {
        let frame = format!("<iframe src='http://{other_site}/gets_broadcasts'></iframe>");
        body = format!("<body>{frame}<script>onload = () => {{ {PAGE_WITH_LOST_PORT} }}</script>");
    }
    if path == "/stays_busy" {
        body = "<body><script>
            onmessage = ({ ports }) => setTimeout(() => {
                parent.postMessage('', '*', ports);
                for (;;);
            });
            </script>"
            .to_owned();
    }
    if path.starts_with("/many_ports?") {
        let script = PAGE_AFTER_MANY_PORTS.replace("OTHER_SITE", &other_site);
        body = format!("<body><script>{script}</script>");
    }
    if path == "/reads_much" {
        body = "<body><script type=module>
            setTimeout(() => fetch('/report/read?part'), 100000);
            const reader = (await fetch('/much')).body.getReader();
            try { while (!(await reader.read()).done); } catch {}
            fetch('/report/read?all');
            </script>"
            .to_owned();
    }
    if path == "/sends_port" {
        body = "<body><script>parent.postMessage('', '*', [new MessageChannel().port2])</script>"
            .to_owned();
    }
    if let Some(query) = path.strip_prefix("/around_broadcasts") {
        body = PAGE_AROUND_BROADCASTS
            .replace("OTHER_SITE", &other_site)
            .replace("QUERY", query);
    }
    if path.starts_with("/broadcasts") {
        body = format!("<body><script>{BROADCASTS}</script>");
    }
    if path == "/gets_broadcasts" {
        body = "<body><script>
            const report = () => parent.postMessage('', '*');
            new BroadcastChannel('name').onmessage = report;
            onstorage = report;
            </script>"
            .to_owned();
    }
    #[cfg(target_os = "linux")]
    if path == "/around_ending" {
        body = PAGE_AROUND_ENDING.replace("OTHER_SITE", &other_site);
    }
    #[cfg(target_os = "linux")]
    if path == "/leaves_ports" {
        body = format!("<body><script>{LEAVES_PORTS}</script>");
    }
    if path == "/crash" {
        body = format!("<body><script>{report}.then(() => {{ {CRASH} }})</script>");
    }
    if path == "/caret" {
        body = PAGE_WITH_A_CARET.to_owned();
    }
    if path == "/odd_title" {
        body = PAGE_WITH_ODD_TITLE.to_owned();
    }
    if path == "/late_titles" {
        body = PAGE_WITH_LATE_TITLES.replace("OTHER_SITE", &other_site);
    }
    if path == "/go_back_to" {
        body = PAGE_TO_GO_BACK_TO.replace("OTHER_SITE", &other_site);
    }
    if path == "/goes_back" {
        body = PAGE_THAT_GOES_BACK.to_owned();
    }
    if path == "/late_refresh" {
        body = PAGE_WITH_LATE_REFRESH.to_owned();
    }
    for (name, page) in [
        ("/with_private_answers?", PAGE_WITH_PRIVATE_ANSWERS),
        ("/without_private_answers?", PAGE_WITHOUT_PRIVATE_ANSWERS),
        ("/after_other_site?", PAGE_AFTER_OTHER_SITE),
    ] {
        if path.starts_with(name) {
            body = page
                .replace("SHARED", LOADED)
                .replace("OTHER_SITE", &other_site);
        }
    }
    if path == "/with_and_without_cookies" {
        body = PAGE_WITH_AND_WITHOUT_COOKIES.replace("OTHER_SITE", &other_site);
    }
    if path == "/sends_bodies" {
        body = PAGE_THAT_SENDS_BODIES.replace("HOST", &format!("localhost:{port}"));
    }
    if path == "/on_shared_domain" {
        body = PAGE_ON_SHARED_DOMAIN.to_owned();
    }
    if path == "/slow" {
        std::thread::sleep(Duration::from_millis(700));
        body = SLOW_PAGE.to_owned();
    }
    if let Some((site, report)) = path
        .strip_prefix("/report/")
        .and_then(|p| p.split_once('?'))
    {
        let _ = reports.send((site.to_owned(), report.to_owned()));
    }
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\n{more_headers}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Reports how much of the announced body really comes.
fn count_body(
    mut connection: TcpStream,
    mut reader: BufReader<TcpStream>,
    name: &str,
    headers: &str,
    reports: &Sender<(String, String)>,
) {
    // Otherwise it waits forever for what is missing.
    let _ = connection.set_read_timeout(Some(Duration::from_secs(5)));
    let mut count = |length: u64| {
        std::io::copy(&mut reader.by_ref().take(length), &mut std::io::sink()).unwrap_or(0)
    };
    let announced = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok());
    let mut report = if let Some(announced) = announced {
        format!("{name} {} of {announced}", count(announced))
    } else {
        let mut sum = 0;
        loop {
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let length = u64::from_str_radix(line.trim(), 16).unwrap_or(0);
            let mut chunk = vec![0; length as usize + 2];
            if reader.read_exact(&mut chunk).is_err() {
                break format!("{name} broke off");
            }
            if length == 0 {
                break format!("{name} {sum} in chunks");
            }
            sum += length;
        }
    };
    let has_password = headers.contains("authorization: basic");
    if has_password {
        report += " with a password";
    }
    let _ = reports.send(("body".to_owned(), report));
    let answer = match name {
        "moved" => "307 Moved\r\nLocation: /body?again",
        "form" if !has_password => "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"test\"",
        _ => "200 OK",
    };
    let _ = write!(
        connection,
        "HTTP/1.1 {answer}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
}

/// Says whether the request had a cookie. Every site may read that, and the browser may keep it.
fn answer_by_cookie(
    mut connection: TcpStream,
    request: &str,
    path: &str,
    headers: &str,
    reports: &Sender<(String, String)>,
) {
    let (_, name) = path.split_once('?').unwrap();
    if name == "sign_in" {
        let _ = write!(
            connection,
            "HTTP/1.1 200 OK\r\nSet-Cookie: by_cookie=a; SameSite=None; Secure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    let body = if headers.contains("by_cookie=a") {
        "yes"
    } else {
        "no"
    };
    // Only the browser knows which answer it has: the tag is the same with and without a cookie.
    let not_changed = headers.contains("if-none-match: \"tag\"");
    let method = request.split(' ').next().unwrap_or_default();
    let more = if not_changed { ", not changed" } else { "" };
    let _ = reports.send((
        "request".to_owned(),
        format!("{method} {path} {body}{more}"),
    ));
    let status = if not_changed {
        "304 Not Modified"
    } else {
        "200 OK"
    };
    let kept = if name.ends_with("checked") {
        "no-cache\r\nETag: \"tag\""
    } else {
        "max-age=600"
    };
    let body = if not_changed { "" } else { body };
    let _ = write!(
        connection,
        "HTTP/1.1 {status}\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: {kept}\r\n\
         Content-Location: /by_cookie?{name}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Answers that depend on who asks, without saying so to the browser. All may be kept.
fn answer_for_site(
    mut connection: TcpStream,
    request: &str,
    name: &str,
    headers: &str,
    other_site: &str,
    reports: &Sender<(String, String)>,
) {
    if request.starts_with("OPTIONS") {
        let _ = write!(
            connection,
            "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\n\
             Access-Control-Allow-Headers: x-auth-token, x-forwarded-host\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    let header = |name: &str| {
        headers
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    };
    let from = header("sec-fetch-site").unwrap_or("none");
    let _ = reports.send(("asked".to_owned(), format!("{name} {from}")));

    let mut status = "200 OK";
    let mut kept = "Cache-Control: max-age=600";
    let mut content_type = "text/javascript";
    let mut body = Vec::new();
    match name {
        "account" => {
            kept = "ETag: \"tag\"";
            content_type = "text/plain";
            body = match header("x-auth-token") {
                Some(_) => "private".into(),
                None => "sign in".into(),
            };
        }
        "profile" if from == "cross-site" => status = "403 Forbidden",
        "profile" => body = "window.profile = 'private'".into(),
        "loader" => {
            let host = header("x-forwarded-host").unwrap_or("own");
            body = format!("window.loader = '{host}'").into();
        }
        "font" => {
            content_type = "font/ttf";
            body = include_bytes!("tiny.ttf").into();
        }
        "page" => {
            content_type = "text/html";
            body = "text".into();
        }
        "first" | "second" => {
            content_type = "text/html";
            body = PAGE_WITH_SHARED_PARTS
                .replace("SHARED", LOADED)
                .replace("OTHER_SITE", other_site)
                .into();
        }
        _ => {}
    }
    let _ = write!(
        connection,
        "HTTP/1.1 {status}\r\nAccess-Control-Allow-Origin: *\r\n{kept}\r\n\
         Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = connection.write_all(&body);
}

/// Opens the first of these pages, and returns what the pages `say`, sorted, until one says `end`.
///
/// Each page has a path, headers and a body. `OWN` stands for the origin of the first one, `NEAR`
/// for another origin of the same site, and `FAR` for another site. All of them have all pages.
/// Pages with `slow` in their path take a second. Who asks for a path with `early` in it is said too.
/// So is what `Accept` says for a path with `accepts` in it.
/// The first request for a path with `fails-at-first` in it gets no answer.
/// What comes after `PAUSE` in a page arrives later.
fn visit(name: &str, pages: &'static [(&str, &str, &str)]) -> Vec<String> {
    let mut said = say_in_order(name, pages);
    said.sort();
    said
}

fn say_in_order(name: &str, pages: &'static [(&str, &str, &str)]) -> Vec<String> {
    say_and_look(name, pages, |_| ()).0
}

/// This test needs one.
const INPUT_METHOD: &str = "input-method";

/// Also looks at the browser just before it's closed.
fn say_and_look<T>(
    name: &str,
    pages: &'static [(&str, &str, &str)],
    look: impl FnOnce(&Browser) -> T,
) -> (Vec<String>, T) {
    let servers = [(); 2].map(|()| listen());
    let [own, other] = [0, 1].map(|i| servers[i].0);
    let (sender, reports) = channel();
    let heard = Arc::new(Mutex::new(String::new()));
    for (_, server) in servers {
        let sender = sender.clone();
        let heard = heard.clone();
        handle_connections(server, move |mut connection| {
            let mut reader = BufReader::new(connection.try_clone().unwrap());
            let lines = reader.by_ref().lines().map_while(Result::ok);
            let headers: Vec<_> = lines.take_while(|line| !line.is_empty()).collect();
            let Some(path) = headers.first().and_then(|line| line.split(' ').nth(1)) else {
                return;
            };
            if let Some(said) = path.strip_prefix("/say?") {
                let said = said.trim_end_matches('&');
                heard.lock().unwrap().push_str(said);
                let _ = sender.send(said.to_owned());
            }
            let header = |name: &str| {
                headers.iter().find_map(|line| {
                    let (found, value) = line.split_once(": ")?;
                    found.eq_ignore_ascii_case(name).then_some(value)
                })
            };
            let sent_by =
                ["sec-fetch-site", "referer"].map(|name| header(name).unwrap_or("nobody"));
            let sent_by = sent_by.join(" ");
            let mut cookies: Vec<_> = header("cookie")
                .into_iter()
                .flat_map(|all| all.split("; "))
                .collect();
            cookies.sort_unstable();
            if path.contains("early") {
                let from = header("referer").map(|page| page.splitn(4, '/').nth(3).unwrap());
                let from = from.unwrap_or("nowhere");
                let _ = sender.send(format!("{} from {from}", &path[1..]));
            }
            if path.contains("accepts") {
                let _ = sender.send(header("accept").unwrap_or("anything").to_owned());
            }
            if path.contains("slow") {
                let seconds = if path.contains("slower") { 4 } else { 1 };
                std::thread::sleep(Duration::from_secs(seconds));
            }
            if path.contains("fails-at-first") && !heard.lock().unwrap().contains(path) {
                heard.lock().unwrap().push_str(path);
                std::thread::sleep(Duration::from_secs(2));
                return;
            }
            if path == "/only-once" && heard.lock().unwrap().contains("only-once") {
                std::thread::sleep(Duration::from_secs(60));
            }
            if let Some(key) = header("sec-websocket-key") {
                return flood(connection, reader, key, path, &sender);
            }
            let path = path.split('?').next();
            let page = pages.iter().find(|page| Some(page.0) == path);
            let heard = heard.lock().unwrap().clone();
            // Pages can ask for what was said so far.
            let (headers, body) = page.map_or(("Content-Type: text/html", &*heard), |page| {
                (page.1, page.2)
            });
            let say = "let said = Promise.resolve();
                        const say = name => said = said.then(() =>
                            fetch('OWN/say?' + name, { mode: 'no-cors' }));
                        const wait = time => new Promise(done => setTimeout(done, time));";
            let [headers, body] = [headers, body].map(|text| {
                text.replace("SAY", say)
                    .replace("SENT-BY", &sent_by)
                    .replace("COOKIES", &cookies.join(" "))
                    .replace("OWN", &format!("http://localhost:{own}"))
                    .replace("NEAR", &format!("http://localhost:{other}"))
                    .replace("FAR", &format!("http://127.0.0.1:{other}"))
            });
            let is_known = headers.contains("ETag:") && header("if-none-match").is_some();
            let body = if is_known { String::new() } else { body };
            let status = if is_known {
                "304 Not Modified"
            } else if headers.contains("Location:") {
                "302 Found"
            } else if let Some((_, realm)) = headers.split_once("WWW-Authenticate: Basic realm=\"")
                // The name of the area is also what opens it.
                && header("authorization").and_then(|it| it.strip_prefix("Basic "))
                    != realm.split('"').next()
            {
                "401 Unauthorized"
            } else if path.is_some_and(|path| path.starts_with("/nothing")) {
                "204 No Content"
            } else if path.is_some_and(|path| path.starts_with("/missing")) {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let store = if headers.contains("Cache-Control:") {
                ""
            } else {
                "Cache-Control: no-store\r\n"
            };
            let (body, rest) = body.split_once("PAUSE").unwrap_or((&body, ""));
            let _ = write!(
                connection,
                "HTTP/1.1 {status}\r\n{headers}\r\n{store}\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() + rest.len()
            );
            if !rest.is_empty() {
                std::thread::sleep(Duration::from_secs(2));
                let _ = connection.write_all(rest.as_bytes());
            }
        });
    }
    let temporary = temporary_folder(name);
    let address = format!("http://localhost:{own}{}", pages[0].0);
    let mut command = Browser::command(&address, &temporary);
    if pages.iter().any(|page| page.0.starts_with("/v5/")) {
        command.env("TEST_SAFE_BROWSING", format!("http://127.0.0.1:{other}"));
    }
    #[cfg(target_os = "linux")]
    if pages.iter().any(|page| page.2.contains("getUserMedia")) {
        command.env("ALSA_CONFIG_PATH", made_up_microphone(&temporary));
    }
    if name == INPUT_METHOD {
        command.envs([("XMODIFIERS", "@im=input-method"), ("LC_ALL", "C.UTF-8")]);
    }
    let browser = Browser::start(&mut command);
    let mut said = Vec::new();
    // Some pages never stop.
    let end = Instant::now() + Duration::from_secs(180);
    loop {
        match reports.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(text) if text == "end" => break,
            Ok(text) => said.push(text),
            Err(_) => panic!("the page didn't get to its end, only to {said:?}"),
        }
    }
    let seen = look(&browser);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    (said, seen)
}

/// Sends one message after another through a WebSocket until the browser closes it. If the path has
/// `stubborn` in it, that changes nothing. If it has `upload` in it, this takes 300 MB instead, and
/// needs a moment for each.
fn flood(
    mut connection: TcpStream,
    mut reader: BufReader<TcpStream>,
    key: &str,
    path: &str,
    sender: &Sender<String>,
) {
    let mut headers = HeaderMap::new();
    headers.insert("sec-websocket-key", key.parse().unwrap());
    let key: SecWebsocketKey = headers.typed_get().unwrap();
    headers.typed_insert(SecWebsocketAccept::from(key));
    let accept = headers["sec-websocket-accept"].to_str().unwrap();
    let _ = write!(
        connection,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if path.contains("upload") {
        for _ in 0..300 {
            let mut part = reader.by_ref().take(1_000_000);
            if std::io::copy(&mut part, &mut std::io::sink()).ok() != Some(1_000_000) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = sender.send("arrived".to_owned());
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
        return;
    }
    let is_closed = Arc::new(AtomicBool::new(false));
    let (closed, sender, path) = (is_closed.clone(), sender.clone(), path.to_owned());
    std::thread::spawn(move || {
        // The pages send no messages, so this is the start of the one that closes it.
        if reader.read_exact(&mut [0]).is_ok() {
            let _ = sender.send(format!("told-{path}"));
            closed.store(!path.contains("stubborn"), Ordering::SeqCst);
            let _ = std::io::copy(&mut reader, &mut std::io::sink());
        }
    });
    let mut message = vec![0x82, 127];
    message.extend(1_000_000_u64.to_be_bytes());
    message.resize(message.len() + 1_000_000, 0);
    while !is_closed.load(Ordering::SeqCst) {
        if connection.write_all(&message).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // "Going away", the same as the browser said.
    let _ = connection.write_all(&[0x88, 2, 3, 0xe9]);
    // The browser waits for this a while.
    let _ = connection.shutdown(Shutdown::Write);
}

/// The ids of the page processes.
#[cfg(target_os = "linux")]
fn page_processes(browser: &Browser) -> Vec<String> {
    let children = Command::new("pgrep")
        .args(["-P", &browser.0.id().to_string()])
        .output()
        .unwrap();
    let children = String::from_utf8(children.stdout).unwrap();
    children.lines().map(str::to_owned).collect()
}

/// Files that a site keeps for other people, with types that can't be shown or that say little.
#[test]
#[ignore = "opens a browser window"]
fn files_of_other_people_do_not_get_the_origin_of_their_site() {
    const FILE: &str = "<body><script>SAY say(location.search.slice(1) + '-' + origin)</script>";
    let said = visit(
        "types",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="/unknown?unknown"></iframe>
                <iframe src="/unknown_in_sandbox?unknown_in_sandbox"></iframe>
                <iframe src="/unclear?unclear"></iframe>
                <iframe src="/feed?feed"></iframe>
                <iframe name="text" src="/text"></iframe>
                <iframe src="/xhtml?xhtml"></iframe>
                <iframe src="/odd_sandbox?odd_sandbox"></iframe>
                <iframe src="/two_sandboxes?two_sandboxes"></iframe>
                <iframe src="/in_sandbox?in_sandbox"></iframe>
                <script>SAY onload = async () => {
                    say(frames.text.document.body.textContent);
                    await wait(3000);
                    say("end");
                };</script>"#,
            ),
            (
                "/unknown",
                "Content-Type: a/b;c=\"<script>fetch('OWN/say?unknown')</script>\"",
                "",
            ),
            (
                "/unknown_in_sandbox",
                "Content-Type: a/b;c=\"<script>fetch('OWN/say?unknown')</script>\"\r\n\
                 Content-Security-Policy: sandbox allow-scripts",
                "",
            ),
            (
                "/text",
                "Content-Type: text/plain; charset=utf-8\r\nX-Content-Type-Options: nosniff",
                "shown",
            ),
            ("/unclear", "Content-Type: text/plain charset=utf-8", FILE),
            (
                "/feed",
                "Content-Type: application/rss+xml",
                "<body xmlns='http://www.w3.org/1999/xhtml'><script>SAY say('feed')</script></body>",
            ),
            (
                "/xhtml",
                "Content-Type: application/xhtml+xml",
                "<body xmlns='http://www.w3.org/1999/xhtml'><script><![CDATA[SAY say('xhtml')]]>\
                 </script></body>",
            ),
            (
                "/odd_sandbox",
                "Content-Type: text/html\r\n\
                 Content-Security-Policy: sandbox allow-scripts; é",
                FILE,
            ),
            (
                "/two_sandboxes",
                "Content-Type: text/html\r\nContent-Security-Policy: \
                 sandbox allow-scripts allow-same-origin, sandbox allow-scripts",
                FILE,
            ),
            (
                "/in_sandbox",
                "Content-Type: text/html\r\nContent-Security-Policy: sandbox allow-scripts",
                r#"<script>SAY say("in_sandbox-" + origin);
                const page = "<script>fetch('OWN/say?written-' + origin)<\/script>";
                onload = () => location = "javascript:" + JSON.stringify(page);</script>"#,
            ),
        ],
    );
    let expected = [
        "in_sandbox-null",
        "odd_sandbox-null",
        "shown",
        "two_sandboxes-null",
        "written-null",
        "xhtml",
    ];
    assert_eq!(said, expected);
}

#[test]
#[ignore = "opens a browser window"]
fn forms_only_go_where_the_page_allows_it() {
    let said = visit(
        "form-action",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: form-action 'self'",
                r#"<iframe name="a"></iframe><iframe name="b"></iframe><iframe name="c"></iframe>
                <iframe name="d"></iframe><iframe name="e"></iframe><iframe name="f"></iframe>
                <iframe src="/moves_too"></iframe>
                <form target="a" action="NEAR/say"><input type="hidden" name="get"></form>
                <form target="b" action="NEAR/say?post" method="post"></form>
                <form target="c" action="/say"><button formaction="FAR/say?button"
                    formmethod="post"></button></form>
                <form target="d" action="/moves" method="post"></form>
                <form target="e" action="/moves"></form>
                <form target="f" action="/say?allowed" method="post"></form>
                <form action="FAR/say?whole_tab" method="post"></form>
                <script>SAY
                onload = async () => {
                    for (const form of document.forms) form.requestSubmit(form.elements[0]?.type
                        === "submit" ? form.elements[0] : null);
                    await wait(3000);
                    say("end");
                };</script>"#,
            ),
            ("/moves", "Location: NEAR/say?moved", ""),
            ("/moves_too", "Location: NEAR/say?no_form", ""),
        ],
    );
    assert_eq!(said, ["allowed", "no_form"]);
}

#[test]
#[ignore = "opens a browser window"]
fn frames_cannot_replace_their_neighbours_or_the_page_around_them() {
    const TRIES: &str = r#"<iframe name="inner"></iframe>
        <script>SAY
        const from = location.search.slice(1);
        onload = async () => {
            await wait(1000);
            const tries = {
                location: () => parent.frames.neighbour.location = "OWN/say?location-" + from,
                replace: () => parent.frames[0].location.replace("OWN/say?replace-" + from),
                open: () => open("OWN/say?open-" + from, "neighbour"),
                parent: () => open("OWN/say?parent-" + from, "_parent"),
                top: () => top.location = "OWN/say?top-" + from,
                inner: () => open("OWN/say?inner-" + from, "inner"),
            };
            for (const attempt of Object.values(tries)) {
                try { attempt(); } catch {}
                await wait(100);
            }
            for (const target of ["neighbour", "_top"]) {
                const link = document.createElement("a");
                link.href = "OWN/say?link-" + from;
                link.target = target;
                document.body.append(link);
                link.click();
                const form = document.createElement("form");
                form.action = "OWN/say?form-" + from;
                form.method = "post";
                form.target = target;
                document.body.append(form);
                form.submit();
            }
        };</script>"#;
    let said = visit(
        "neighbours",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe name="neighbour" src="NEAR/empty"></iframe>
                <iframe src="FAR/tries?far"></iframe>
                <iframe src="/tries_in_sandbox?sandboxed"></iframe>
                <script>SAY
                onload = async () => {
                    await wait(4000);
                    frames[0].location = "/say?own";
                    await wait(1000);
                    say("end");
                };</script>"#,
            ),
            ("/tries", "Content-Type: text/html", TRIES),
            (
                "/tries_in_sandbox",
                "Content-Type: text/html\r\n\
                 Content-Security-Policy: sandbox allow-scripts allow-forms",
                TRIES,
            ),
        ],
    );
    assert_eq!(said, ["inner-far", "inner-sandboxed", "own"]);
}

#[test]
#[ignore = "opens a browser window"]
fn frames_only_show_what_the_page_around_them_allows() {
    let said = visit(
        "frame-src",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: frame-src 'self'",
                r#"<iframe name="a" src="/empty"></iframe><iframe name="b" src="/empty"></iframe>
                <iframe name="c" src="/empty"></iframe><iframe name="d" src="/empty"></iframe>
                <iframe name="e" src="/empty"></iframe><iframe src="/goes_away"></iframe>
                <iframe src="NEAR/say?address"></iframe>
                <a target="a" href="FAR/say?link"></a>
                <script>SAY
                onload = async () => {
                    document.links[0].click();
                    frames.b.location = "NEAR/say?location";
                    open("FAR/say?open", "c");
                    frames.d.location = "/moves";
                    open("/say?allowed", "e");
                    await wait(3000);
                    say("end");
                };</script>"#,
            ),
            (
                "/goes_away",
                "Content-Type: text/html",
                r#"<script>onload = () => location = "FAR/say?itself";</script>"#,
            ),
            ("/moves", "Location: FAR/say?moved", ""),
        ],
    );
    assert_eq!(said, ["allowed"]);
}

#[test]
#[ignore = "opens a browser window"]
fn style_sheets_of_other_sites_stay_private() {
    let said = visit(
        "style-sheets",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<style>@import "FAR/text"; @import "FAR/untyped"; @import "FAR/sheet";
                    @import "/own.css";</style>
                <link rel="stylesheet" href="/own_with_late.css">
                <link rel="stylesheet" href="FAR/shared" crossorigin>
                <link rel="stylesheet" href="FAR/untyped">
                <p style="font-family: other">text</p>
                <script>SAY
                const can_read = sheet => { try { return !!sheet.cssRules; } catch {} };
                const next = (target, name) =>
                    new Promise(done => target.addEventListener(name, done, { once: true }));
                onload = async () => {
                    const style = getComputedStyle(document.documentElement);
                    for (const name of ["text", "untyped", "sheet", "own", "shared"])
                        if (style.getPropertyValue("--" + name)) say("applied-" + name);

                    // The import of the first sheet arrives after the second sheet.
                    const link = document.querySelector("link");
                    if (can_read(link.sheet)) say("own-sheet");
                    link.href = "/own_with_late.css?again";
                    await wait(300);
                    link.remove();
                    link.href = "FAR/private.css";
                    document.head.append(link);
                    for (let i = 0; i < 20; i++) {
                        await wait(100);
                        if (link.sheet && can_read(link.sheet)) say("other-sheet");
                    }
                    const other = link.sheet;
                    link.href = "/own.css";
                    await next(link, "load");
                    if (can_read(other) || link.sheet === other) say("other-sheet-later");
                    if (can_read(link.sheet)) say("own-sheet-again");

                    const names = performance.getEntriesByType("resource").map(entry =>
                        new URL(entry.name).pathname.slice(1));
                    for (const name of new Set(names))
                        if (name.startsWith("hidden") || name.startsWith("own")) say(name);
                    say("end");
                };</script>"#,
            ),
            (
                "/text",
                "Content-Type: text/plain",
                "{}:root{--text:a secret",
            ),
            ("/untyped", "X-Other: 1", "{}:root{--untyped:a secret"),
            (
                "/shared",
                "Access-Control-Allow-Origin: *",
                ":root { --shared: 1 }",
            ),
            ("/sheet", "Content-Type: text/css", ":root { --sheet: 1 }"),
            (
                "/own.css",
                "Content-Type: text/css",
                "@import '/own_import.css'; :root { --own: 1; background: url(/own.svg) }",
            ),
            (
                "/own_with_late.css",
                "Content-Type: text/css",
                "@import '/slow.css';",
            ),
            ("/own_import.css", "Content-Type: text/css", ""),
            ("/slow.css", "Content-Type: text/css", ""),
            (
                "/private.css",
                "Content-Type: text/css",
                "@import '/hidden.css'; p { background: url(/hidden.svg) }
                @font-face { font-family: other; src: url(/hidden.woff) }",
            ),
            (
                "/hidden.css",
                "Content-Type: text/css",
                "@import '/hidden_too.css';",
            ),
            ("/hidden_too.css", "Content-Type: text/css", ""),
            (
                "/hidden.svg",
                "Content-Type: image/svg+xml",
                "<svg xmlns='http://www.w3.org/2000/svg' width='7' height='7'/>",
            ),
        ],
    );
    let expected = [
        "applied-own",
        "applied-shared",
        "applied-sheet",
        "own-sheet",
        "own-sheet-again",
        "own.css",
        "own.svg",
        "own_import.css",
        "own_with_late.css",
    ];
    assert_eq!(said, expected);
}

const PAGE_THAT_CHANGES_ITS_STYLE_SHEET: &str = r#"<!DOCTYPE html>
<script>SAY
(async () => {
    UNTIL
    const link = document.querySelector("link");
    link.onload = link.onerror = ({ type }) => say(type);
    link.href = "/slow_new.css";
    await wait(3000);
    say(getComputedStyle(document.documentElement).getPropertyValue("--new"));
    say("end");
})();</script>
<link rel="stylesheet" href="/old.css">"#;

#[test]
#[ignore = "opens a browser window"]
fn a_late_import_does_not_stop_a_page_that_changed_its_style_sheet() {
    // The import has started by then, or the style sheet has arrived and is read on another thread.
    let started = "await wait(500);";
    let arrived = "const { port1, port2 } = new MessageChannel();
        while (!performance.getEntriesByType('resource').some(({ name }) => name.endsWith('old.css')))
            await new Promise(next => { port1.onmessage = next; port2.postMessage(''); });
        for (const start = Date.now(); Date.now() < start + 100;);";
    for (name, until) in [("started", started), ("arrived", arrived)] {
        let page = PAGE_THAT_CHANGES_ITS_STYLE_SHEET.replace("UNTIL", until);
        let pages = [
            ("/", "Content-Type: text/html", &*page.leak()),
            (
                "/old.css",
                "Content-Type: text/css",
                "@import '/slow_missing.css';",
            ),
            ("/slow_missing.css", "Content-Type: text/html", ""),
            (
                "/slow_new.css",
                "Content-Type: text/css",
                ":root { --new: applied }",
            ),
        ];
        let said = visit(&format!("late-import-{name}"), pages.to_vec().leak());
        assert_eq!(said, ["applied", "load"], "{name}");
    }
}

/// Text is no HTML, whatever is in it, and rules count before the page has read them.
#[test]
#[ignore = "opens a browser window"]
fn nothing_is_loaded_ahead_of_the_page() {
    const STRAYS: &str = r#"["<script></script><img src='/say?strayed'>"]"#;
    let said = visit(
        "ahead",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="/json"></iframe><iframe src="/text"></iframe>
                <iframe src="/xml"></iframe><iframe src="/with_rules"></iframe>
                <script>SAY onload = async () => { await wait(1000); say("end"); };</script>"#,
            ),
            ("/json", "Content-Type: application/json", STRAYS),
            ("/text", "Content-Type: text/plain", STRAYS),
            ("/xml", "Content-Type: text/xml", STRAYS),
            (
                "/with_rules",
                "Content-Type: text/html\r\nContent-Security-Policy: default-src 'none'",
                STRAYS,
            ),
        ],
    );
    assert!(said.is_empty(), "{said:?}");
}

/// In the rules of a page, `'self'` is the server that sent them, whoever starts the load.
#[test]
#[ignore = "opens a browser window"]
fn rules_about_self_mean_the_server_of_the_page() {
    let said = visit(
        "self",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: frame-src 'self' FAR",
                r#"<iframe src="FAR/pay?header"></iframe><iframe src="FAR/strays"></iframe>
                <iframe src="FAR/bounces"></iframe><iframe src="/with_meta"></iframe>
                <iframe src="/in_sandbox"></iframe><iframe src="/in_sandbox_with_meta"></iframe>
                <iframe src="/without_server"></iframe>
                <script>SAY
                document.addEventListener("securitypolicyviolation",
                    ({ originalPolicy }) => say("words-" + originalPolicy.split(" ").length));
                onload = async () => { await wait(4000); say("end"); };</script>"#,
            ),
            (
                "/with_meta",
                "Content-Type: text/html",
                r#"<meta http-equiv="Content-Security-Policy" content="frame-src 'SELF' FAR">
                <iframe src="FAR/pay?meta"></iframe><iframe src="FAR/strays"></iframe>"#,
            ),
            (
                "/pay",
                "Content-Type: text/html",
                r#"<script>onload = () =>
                    location = "OWN/say?back-" + location.search.slice(1);</script>"#,
            ),
            (
                "/strays",
                "Content-Type: text/html",
                r#"<script>onload = () => location = "NEAR/say?strayed";</script>"#,
            ),
            ("/bounces", "Location: OWN/say?bounced", ""),
            (
                "/in_sandbox",
                "Content-Type: text/html\r\n\
                 Content-Security-Policy: sandbox allow-forms allow-scripts; form-action 'self'",
                r#"<iframe name="a"></iframe><iframe name="b"></iframe>
                <form target="a" action="/say?form-header" method="post"></form>
                <form target="b" action="NEAR/say?form-strayed" method="post"></form>
                <script>for (const form of document.forms) form.submit();</script>"#,
            ),
            (
                "/in_sandbox_with_meta",
                "Content-Type: text/html\r\n\
                 Content-Security-Policy: sandbox allow-forms allow-scripts",
                r#"<meta http-equiv="Content-Security-Policy" content="form-action 'self'">
                <iframe name="a"></iframe><iframe name="b"></iframe>
                <form target="a" action="/say?form-meta" method="post"></form>
                <form target="b" action="NEAR/say?form-strayed" method="post"></form>
                <script>for (const form of document.forms) form.submit();</script>"#,
            ),
            (
                "/without_server",
                "Content-Type: text/html",
                r#"<script>
                const page = (rules, name) =>
                    `<meta http-equiv="Content-Security-Policy" content="${rules}">
                    <form action="OWN/say?${name}" method="post"></form>
                    <script>document.forms[0].submit()<\/script>`;
                const add = (name, value, sandbox) => {
                    const frame = document.createElement("iframe");
                    if (sandbox) frame.sandbox = sandbox;
                    frame[name] = value;
                    document.body.append(frame);
                };
                onload = () => {
                    const own = "form-action 'self'";
                    add("src", "data:text/html," + escape(page(own, "strayed-data")));
                    add("src", "data:text/html," + escape(page("", "data")));
                    add("srcdoc", page(own, "strayed-srcdoc"), "allow-forms allow-scripts");
                    add("srcdoc", page("", "srcdoc-sandbox"), "allow-forms allow-scripts");
                    add("srcdoc", page(own, "srcdoc"));
                };</script>"#,
            ),
        ],
    );
    let expected = [
        "back-header",
        "back-meta",
        "bounced",
        "data",
        "form-header",
        "form-meta",
        "srcdoc",
        "srcdoc-sandbox",
        // The report shows the rules as the server sent them.
        "words-3",
    ];
    assert_eq!(said, expected);
}

/// A page in a sandbox has no origin that rules could name.
#[test]
#[ignore = "opens a browser window"]
fn pages_with_rules_open_in_a_sandbox() {
    let said = visit(
        "rules-in-sandbox",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe sandbox="allow-scripts" src="/around"></iframe>
                <script>SAY setTimeout(() => say("end"), 4000);</script>"#,
            ),
            (
                "/around",
                "Content-Type: text/html",
                r#"<iframe src="/open?own"></iframe><iframe src="FAR/open?far"></iframe>
                <iframe src="/closed?own"></iframe><iframe src="FAR/closed?far"></iframe>"#,
            ),
            (
                "/open",
                "Content-Type: text/html\r\nContent-Security-Policy: img-src *",
                "<script>SAY say(location.search.slice(1));</script>",
            ),
            (
                "/closed",
                "Content-Type: text/html\r\nContent-Security-Policy: frame-ancestors 'self'",
                "<script>SAY say('closed-' + location.search.slice(1));</script>",
            ),
        ],
    );
    assert_eq!(said, ["far", "own"]);
}

#[test]
#[ignore = "opens a browser window"]
fn x_frame_options_are_about_every_page_around() {
    let said = visit(
        "x-frame-options",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="/same?own"></iframe><iframe src="FAR/same?far"></iframe>
                <iframe src="/denied"></iframe><iframe src="FAR/around"></iframe>
                <script>SAY setTimeout(() => say("end"), 4000);</script>"#,
            ),
            (
                "/around",
                "Content-Type: text/html",
                r#"<iframe src="OWN/same?inside"></iframe><script>SAY say("around");</script>"#,
            ),
            (
                "/same",
                "Content-Type: text/html\r\nX-Frame-Options: SAMEORIGIN",
                "<script>SAY say(location.search.slice(1));</script>",
            ),
            (
                "/denied",
                "Content-Type: text/html\r\nX-Frame-Options: DENY",
                "<script>SAY say('denied');</script>",
            ),
        ],
    );
    assert_eq!(said, ["around", "own"]);
}

/// The frames are still loading when the forms are sent to them.
#[test]
#[ignore = "opens a browser window"]
fn a_refused_form_does_not_hold_up_its_target() {
    const PAGE: &str = r#"<iframe name="target" src="/still_loading"></iframe>
        <form target="target" action="NEAR/say?sent" method="post"></form>
        <script>SAY const name = location.search.slice(1);
        onload = () => say("page-" + name);
        document.querySelector("iframe").onload = () => say("frame-" + name);
        setTimeout(() => document.forms[0].submit(), 400);</script>"#;
    let said = visit(
        "refused-form",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="/with_rules?rules"></iframe><iframe src="/without?free"></iframe>
                <iframe src="/around"></iframe>
                <script>SAY setTimeout(() => say("end"), 5000);</script>"#,
            ),
            (
                "/with_rules",
                "Content-Type: text/html\r\nContent-Security-Policy: form-action 'self'",
                PAGE,
            ),
            ("/without", "Content-Type: text/html", PAGE),
            (
                "/around",
                "Content-Type: text/html",
                r#"<iframe name="neighbour" src="/still_loading"></iframe>
                <iframe src="NEAR/pushes"></iframe>
                <script>SAY onload = () => say("page-around");
                document.querySelector("iframe").onload = () => say("frame-around");</script>"#,
            ),
            (
                "/pushes",
                "Content-Type: text/html",
                r#"<form target="neighbour" action="OWN/say?pushed" method="post"></form>
                <script>setTimeout(() => document.forms[0].submit(), 400);</script>"#,
            ),
            (
                "/still_loading",
                "Content-Type: text/html",
                r#"<img src="/slow">"#,
            ),
        ],
    );
    let expected = [
        "frame-around",
        "frame-free",
        "frame-rules",
        "page-around",
        "page-free",
        "page-rules",
        "sent",
    ];
    assert_eq!(said, expected);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn shared_workers_without_a_script_end() {
    let (said, workers) = say_and_look(
        "shared-workers",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY (async () => {
                    new SharedWorker("/works.js");
                    for (const name of ["missing", "missing", "broken", "module"]) {
                        const options = name === "module" ? { type: "module" } : {};
                        const worker = new SharedWorker("/" + name + ".js", options);
                        await new Promise(done => worker.onerror = done);
                        say(name);
                    }
                    await wait(1000);
                    say("end");
                })();</script>"#,
            ),
            ("/works.js", "Content-Type: text/javascript", ""),
            ("/broken.js", "Content-Type: text/javascript", "}"),
        ],
        |browser| {
            let mut names = vec![];
            for id in page_processes(browser) {
                for thread in std::fs::read_dir(format!("/proc/{id}/task")).unwrap() {
                    let name = std::fs::read_to_string(thread.unwrap().path().join("comm"));
                    names.extend(name.into_iter().filter(|name| name.starts_with("SWW:")));
                }
            }
            names
        },
    );
    assert_eq!(said, ["missing", "missing", "broken", "module"]);
    assert_eq!(workers.len(), 1, "{workers:?}");
}

#[test]
#[ignore = "opens a browser window"]
fn a_large_file_waits_in_its_page_until_a_server_takes_it() {
    let said = say_in_order(
        "upload",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<script>SAY
            const socket = new WebSocket("OWN/upload");
            socket.onclose = () => say("closed");
            socket.onopen = async () => {
                const part = new Uint8Array(1_000_000);
                for (let sent = 0; sent < 300; sent++) socket.send(part);
                socket.close();
                await wait(500);
                if (socket.bufferedAmount > 100_000_000) say("waiting");
                while (socket.bufferedAmount) await wait(100);
                await wait(1000);
                say("end");
            };</script>"#,
        )],
    );
    assert_eq!(said, ["waiting", "arrived"]);
}

#[test]
#[ignore = "opens a browser window"]
fn closed_sockets_make_room_for_others() {
    let said = say_in_order(
        "many-sockets",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<script>SAY (async () => {
                let opened = 0;
                for (let count = 0; count < 150; count++) {
                    await new Promise(done => {
                        const socket = new WebSocket("OWN/socket");
                        socket.onopen = () => { opened++; socket.close(); };
                        socket.onclose = done;
                    });
                }
                await say("opened-" + opened);
                say("end");
            })();</script>"#,
        )],
    );
    // The server says something for each one as well.
    assert!(said.contains(&"opened-150".to_owned()), "{said:?}");
}

/// Opens a WebSocket, and another one when it's closed.
const WORKER_WITH_SOCKET: &str = r#"SAY
    const name = location.search.slice(1);
    const connect = () => {
        const socket = new WebSocket("OWN/socket?" + name);
        socket.binaryType = "arraybuffer";
        socket.onopen = () => say("open-" + name);
        socket.onclose = ({ code }) => { say("closed-" + name + "-" + code); connect(); };
    };
    connect();"#;

#[test]
#[ignore = "opens a browser window"]
fn sockets_of_workers_close_while_their_page_is_in_the_history() {
    let said = say_in_order(
        "sockets",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY
                let opened = false;
                onpageshow = async () => {
                    if (!opened) {
                        new Worker("/worker.js?own");
                        new SharedWorker("/worker.js?shared");
                    }
                    await wait(2000);
                    if (opened) return say("end");
                    opened = true;
                    location = "FAR/after";
                };</script>"#,
            ),
            (
                "/worker.js",
                "Content-Type: text/javascript\r\nContent-Security-Policy: connect-src 'self'",
                WORKER_WITH_SOCKET,
            ),
            (
                "/after",
                "Content-Type: text/html",
                r#"<script>SAY onload = async () => {
                    await wait(2000);
                    await say("back");
                    history.back();
                };</script>"#,
            ),
        ],
    );
    let mut parts: Vec<_> = said
        .split(|said| said == "back")
        .map(<[_]>::to_vec)
        .collect();
    parts.iter_mut().for_each(|part| part.sort());
    let before = [
        "open-own",
        "open-shared",
        "told-/socket?own",
        "told-/socket?shared",
    ];
    let after = [
        "closed-own-1001",
        "closed-shared-1001",
        "open-own",
        "open-shared",
    ];
    assert_eq!(parts, [before, after]);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn paused_workers_do_not_collect_messages() {
    let (said, kilobytes) = say_and_look(
        "paused-sockets",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>
                new Worker("/worker.js?own");
                new Worker("/worker.js?stubborn");
                setTimeout(() => location = "FAR/after", 2000);</script>"#,
            ),
            (
                "/worker.js",
                "Content-Type: text/javascript",
                WORKER_WITH_SOCKET,
            ),
            (
                "/after",
                "Content-Type: text/html",
                r#"<script>SAY setTimeout(() => say("end"), 12000);</script>"#,
            ),
        ],
        |browser| {
            let used = page_processes(browser).into_iter().map(|id| {
                let status = std::fs::read_to_string(format!("/proc/{id}/status")).unwrap();
                let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"));
                let kilobytes = line.unwrap().trim().trim_end_matches(" kB");
                kilobytes.parse::<u64>().unwrap()
            });
            used.max().unwrap()
        },
    );
    assert!(
        said.contains(&"told-/socket?stubborn".to_owned()),
        "{said:?}"
    );
    assert!(kilobytes < 400_000, "{kilobytes} kB");
}

#[test]
#[ignore = "opens a browser window"]
fn workers_wait_while_their_page_is_in_the_history() {
    let said = say_in_order(
        "workers",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe></iframe><script>SAY
                const { Worker: OldWorker, SharedWorker: OldSharedWorker } = frames[0];
                let opened = false;
                onpageshow = async () => {
                    if (opened) {
                        await wait(1000);
                        return say("end");
                    }
                    opened = true;
                    document.querySelector("iframe").remove();
                    for (const Kept of [OldWorker, OldSharedWorker])
                        try { new Kept("/beats.js?kept"); } catch ({ name }) { say(name); }
                    new Worker("/beats.js?dedicated");
                    new Worker("/beats.js?busy");
                    new Worker("/outer.js");
                    new SharedWorker("/beats.js?shared");
                    await wait(1000);
                    location = "FAR/after";
                };</script>"#,
            ),
            (
                "/beats.js",
                "Content-Type: text/javascript",
                r#"SAY
                const name = location.search.slice(1);
                if (name === "busy") for (;;) {
                    fetch("/say?busy");
                    for (const end = Date.now() + 100; Date.now() < end;);
                }
                setInterval(() => say(name), 100);"#,
            ),
            (
                "/outer.js",
                "Content-Type: text/javascript",
                "new Worker('/beats.js?inner');",
            ),
            (
                "/after",
                "Content-Type: text/html",
                r#"<script>SAY
                onload = async () => {
                    await wait(1000);
                    say("left");
                    await wait(1500);
                    await say("back");
                    history.back();
                };</script>"#,
            ),
        ],
    );
    let place = |name| said.iter().position(|said| said == name);
    let (Some(left), Some(back)) = (place("left"), place("back")) else {
        panic!("{said:?}");
    };
    let beats = |said: &[String]| {
        let mut names = said.to_vec();
        names.sort();
        names.dedup();
        names
    };
    let all = ["busy", "dedicated", "inner", "shared"];
    let refused = ["InvalidAccessError"];
    assert_eq!(beats(&said[..left]), [&refused[..], &all].concat());
    assert_eq!(back, left + 1, "{said:?}");
    assert_eq!(beats(&said[back + 1..]), all);
}

/// Finer steps help to measure what a page may not know.
#[test]
#[ignore = "opens a browser window"]
fn every_clock_moves_in_steps() {
    let said = visit(
        "clocks",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<!DOCTYPE html><script>SAY
                const check = (name, ...times) => {
                    const fine = time => Math.abs(time * 10 - Math.round(time * 10)) > 1e-4;
                    say(name + (times.length ? times.some(fine) ? "-fine" : "" : "-missing"));
                };
                const several = read => Array.from({ length: 50 }, read);
                onload = async () => {
                    check("now", ...several(() => performance.now()));
                    check("origin", performance.timeOrigin);
                    // They count from 1970, and not from the start of the computer.
                    const now = Date.now();
                    const isNow = time => Math.abs(now - time) < 20000;
                    say(["since", isNow(performance.timeOrigin),
                        isNow(performance.timing.navigationStart)].join());
                    check("event", ...several(() => new Event("a").timeStamp));
                    check("timeline", ...several(() => new DocumentTimeline().currentTime));
                    check("document", document.timeline.currentTime);
                    check("frame", await new Promise(requestAnimationFrame));
                    check("measure", ...several(() => {
                        performance.mark("a");
                        for (let i = 0; i < 1e4; i++);
                        return performance.measure("b", "a").duration;
                    }));
                    await wait(500);
                    check("entries", ...performance.getEntries().flatMap(
                        ({ startTime, duration }) => [startTime, duration]));
                    const url = URL.createObjectURL(new Blob([
                        "postMessage(Array.from({ length: 50 }, () => performance.now()))"]));
                    const { data } = await new Promise(done => new Worker(url).onmessage = done);
                    check("worker", ...data);
                    say("end");
                };</script>"#,
        )],
    );
    let expected = [
        "document",
        "entries",
        "event",
        "frame",
        "measure",
        "now",
        "origin",
        "since,true,true",
        "timeline",
        "worker",
    ];
    assert_eq!(said, expected);
}

/// The attributes for these are on `body`, but the handlers belong to the window.
#[test]
#[ignore = "opens a browser window"]
fn handlers_for_the_window_need_the_permission_of_the_page() {
    // The rules come from here on one page, and from the server on the other.
    macro_rules! page {
        ($meta:literal) => {
            concat!($meta, r#"<script nonce="a">SAY
        const names = ["afterprint", "beforeprint", "beforeunload", "error", "focus",
            "hashchange", "languagechange", "load", "message", "messageerror", "offline", "online",
            "pagehide", "pageshow", "popstate", "rejectionhandled", "resize", "scroll", "storage",
            "unhandledrejection", "unload"].map(name => "on" + name);
        const check = (way, window) => {
            const set = names.filter(name => window[name]);
            say(`${location.search.slice(1)}-${way}-${set.length === names.length || set}`);
        };
        const text = `<body ${names.map(name => name + '="1"').join(" ")}>`;
        const add = (way, srcdoc) => new Promise(done => {
            const frame = document.createElement("iframe");
            frame.onload = () => done(check(way, frame.contentWindow));
            frame.srcdoc = srcdoc;
            document.body.append(frame);
        });
        onload = async () => {
            onload = null;
            await add("source", text);
            await add("second", "<body>" + text);
            const body = document.createElement("body");
            names.forEach(name => body.setAttribute(name, "1"));
            check("set", window);
            names.forEach(name => window[name] = null);
            await said;
            parent.postMessage("done", "*");
        };</script><body>"#)
        };
    }
    let said = visit(
        "handlers",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY let left = 3;
                onmessage = () => --left || say("end");</script>
                <iframe src="/free?free"></iframe><iframe src="/header?header"></iframe>
                <iframe src="/meta?meta"></iframe>"#,
            ),
            ("/free", "Content-Type: text/html", page!("")),
            (
                "/header",
                "Content-Type: text/html\r\n\
                 Content-Security-Policy: default-src 'none'; connect-src *; script-src 'nonce-a'",
                page!(""),
            ),
            (
                "/meta",
                "Content-Type: text/html",
                page!(
                    r#"<meta http-equiv="Content-Security-Policy" content="script-src 'nonce-a'">"#
                ),
            ),
        ],
    );
    let expected = [
        "free-second-true",
        "free-set-true",
        "free-source-true",
        "header-second-",
        "header-set-",
        "header-source-",
        "meta-second-",
        "meta-set-",
        "meta-source-",
    ];
    assert_eq!(said, expected);
}

/// They have no server that could send any, so they get those of the page that made them.
#[test]
#[ignore = "opens a browser window"]
fn pages_without_a_server_keep_the_rules_of_their_maker() {
    let said = visit(
        "inherited-rules",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: default-src 'none'; \
                 connect-src *; frame-src * blob: data:; script-src 'nonce-a'",
                r#"<iframe name="plain" src="/plain"></iframe><script nonce="a">
                const page = (name, then = "") => `<script>fetch("OWN/say?bad-${name}")<\/script>
                    <script nonce="a">fetch("OWN/say?${name}", { mode: "no-cors" })${then}<\/script>`;
                const file = (text, type) => URL.createObjectURL(new Blob([text], { type }));
                const blob = (...text) => file(page(...text), "text/html");
                const xhtml = `<html xmlns="http://www.w3.org/1999/xhtml">${page("xhtml")}</html>`;
                const add = (src, sandbox) => {
                    const frame = document.createElement("iframe");
                    if (sandbox) frame.sandbox = sandbox;
                    frame.src = src;
                    document.body.append(frame);
                    return frame;
                };
                onload = async () => {
                    // The browser only knows the makers of the newest addresses. It shows others
                    // without scripts.
                    const old = blob("old");
                    for (let i = 0; i < 4096; i++) file("", "text/plain");
                    add(old).onload = ({ target }) =>
                        fetch(`OWN/say?shown-${target.contentDocument.scripts.length}`,
                            { mode: "no-cors" });
                    add(blob("blob"));
                    add(blob("sandboxed"), "allow-scripts");
                    add("data:text/html," + escape(page("data")));
                    add(file(xhtml, "application/xhtml+xml"));
                    // The browser makes the page around a picture itself.
                    const picture = await new Promise(done =>
                        document.createElement("canvas").toBlob(done));
                    add(URL.createObjectURL(picture)).onload = ({ target }) =>
                        fetch(`OWN/say?picture-${target.contentDocument.images[0].width}`,
                            { mode: "no-cors" });
                    frames.plain.postMessage(blob("other"), "*");
                    // Their own rules come after their script, also when they load again.
                    const again = name => `<script nonce="a">
                        const times = location.hash.length;
                        fetch("OWN/say?${name}-" + times, { mode: "no-cors" }).then(() => {
                            if (times < 3) { location.hash += "x"; location.reload(); }
                        });<\/script><meta http-equiv="Content-Security-Policy"
                            content="script-src 'none'; frame-src 'none'">`;
                    add("data:text/html," + escape(again("data")));
                    add(file(again("blob"), "text/html"));
                    const end = `.then(() => setTimeout(() => fetch("OWN/say?end"), 1000))`;
                    setTimeout(() => location = blob("tab", end), 6000);
                };</script>"#,
            ),
            (
                "/plain",
                "Content-Type: text/html",
                r#"<iframe src="FAR/leaves"></iframe><iframe name="empty"></iframe>
                <iframe name="near"></iframe>
                <script>
                let url;
                onmessage = ({ data }) => {
                    if (data) frames.near.location = "NEAR/revokes#" + (url = data);
                    else frames.empty.location = url;
                };</script>"#,
            ),
            (
                // The address belongs to another origin, so this changes nothing.
                "/revokes",
                "Content-Type: text/html",
                r#"<script>URL.revokeObjectURL(location.hash.slice(1));
                parent.postMessage("", "*");</script>"#,
            ),
            (
                "/leaves",
                "Content-Type: text/html\r\nContent-Security-Policy: default-src 'self'; \
                 connect-src *; script-src 'nonce-a'",
                r#"<script nonce="a">
                const page = `<script>fetch("OWN/say?bad-left")<\/script>
                    <script nonce="a">fetch("OWN/say?left", { mode: "no-cors" })<\/script>`;
                onload = () => location = "data:text/html," + escape(page);</script>"#,
            ),
        ],
    );
    assert_eq!(
        said,
        [
            "blob",
            "blob-0",
            "blob-2",
            "blob-3",
            "data",
            "data-0",
            "data-2",
            "data-3",
            "left",
            "other",
            "picture-300",
            "sandboxed",
            "shown-2",
            "tab",
            "xhtml"
        ]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn a_sandbox_of_a_server_ends_with_its_page() {
    let said = visit(
        "sandbox-ends",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: sandbox allow-scripts",
                r#"<script>SAY
                const next = `<script>fetch("OWN/say?result-" + origin, { mode: "no-cors" })
                    .then(() => location = "FAR/next")<\/script>`;
                onload = async () => {
                    await say("first-" + origin);
                    location = "javascript:next";
                };</script>"#,
            ),
            (
                "/next",
                "Content-Type: text/html",
                r#"<iframe src="OWN/in_frame"></iframe><script>SAY
                say("next-" + (origin === "FAR"));
                onmessage = async ({ data, origin }) => {
                    await say("frame-" + data + "-" + (origin === "NEAR"));
                    say("end");
                };</script>"#,
            ),
            (
                "/in_frame",
                "Content-Type: text/html\r\nContent-Security-Policy: sandbox allow-scripts",
                r#"<script>onload = () => location = "NEAR/last";</script>"#,
            ),
            (
                "/last",
                "Content-Type: text/html",
                r#"<script>parent.postMessage(origin === "NEAR", "*");</script>"#,
            ),
        ],
    );
    assert_eq!(
        said,
        ["first-null", "frame-true-true", "next-true", "result-null"]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_survives_frames_with_half_a_type() {
    let said = visit(
        "half-a-type",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="/none"></iframe><iframe src="/space"></iframe>
                <script>SAY onload = () => { say("loaded"); say("end"); };</script>"#,
            ),
            ("/none", "Content-Type: text/", "text"),
            ("/space", "Content-Type: text/ html", "text"),
        ],
    );
    assert_eq!(said, ["loaded"]);
}

/// A frame of another site doesn't stop arriving when the page around it is left.
#[test]
#[ignore = "opens a browser window"]
fn a_page_that_was_left_while_it_arrived_is_whole_later() {
    let said = visit(
        "left-early",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="FAR/frame"></iframe>
                <a href="/next"></a>
                <script>onmessage = () => document.querySelector("a").click();</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<body><script>SAY say("first"); parent.postMessage("", "*");
                onload = () => setTimeout(() => say("end"), 1000);</script>
                PAUSE<iframe src="/say?inner"></iframe>"#,
            ),
            (
                "/next",
                "Content-Type: text/html",
                "<script>SAY say('next'); setTimeout(() => history.back(), 3000);</script>",
            ),
        ],
    );
    assert_eq!(said, ["first", "inner", "next"]);
}

#[test]
#[ignore = "opens a browser window"]
fn a_part_of_a_blob_keeps_the_whole() {
    let said = say_in_order(
        "part-of-blob",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<body><script>SAY
            onload = async () => {
                const part = new Blob(["abcdef"]).slice(1, 3);
                const read = async () => (await fetch(URL.createObjectURL(part))).text();
                say("first-" + await read());
                // The engine clears up what nothing uses.
                for (let i = 0; i < 60; i++) {
                    Array.from({ length: 200000 }, (_, i) => ({ i }));
                    new ArrayBuffer(20 << 20);
                    await wait(30);
                }
                say("second-" + await read());
                say("end");
            };</script>"#,
        )],
    );
    assert_eq!(said, ["first-bc", "second-bc"]);
}

/// The page is in the history when its frame arrives.
#[test]
#[ignore = "opens a browser window"]
fn a_frame_that_arrives_too_late_does_not_change_the_history() {
    let said = say_in_order(
        "late-frame",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="FAR/frame"></iframe><script>SAY
                onmessage = () => setTimeout(() => location = "/next", 300);
                onpageshow = ({ persisted }) => { if (persisted) say("back").then(() => say("end")); };
                </script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<script>onload = () => setTimeout(() => {
                    location = "/slow";
                    parent.postMessage("", "*");
                }, 500);</script>"#,
            ),
            (
                "/slow",
                "Content-Type: text/html",
                "<script>SAY say('late');</script>",
            ),
            (
                "/next",
                "Content-Type: text/html",
                "<script>SAY say('next'); setTimeout(() => history.back(), 3000);</script>",
            ),
        ],
    );
    // The script of a page that arrives in the history doesn't always run.
    let said: Vec<_> = said.iter().filter(|said| *said != "late").collect();
    assert_eq!(said, ["next", "back"]);
}

/// Loads that are only a hint need the permission of the page like all others.
#[test]
#[ignore = "opens a browser window"]
fn links_follow_the_rules_of_their_page() {
    let said = visit(
        "links",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: default-src 'none'; \
                 connect-src OWN; frame-src OWN; script-src 'nonce-a'",
                r#"<link rel="prefetch" href="NEAR/say?bad-prefetch">
                <link rel="preload" as="image" href="NEAR/say?bad-preload">
                <iframe src="/open"></iframe><body><script nonce="a">SAY
                const links = way => `<link rel="prefetch" href="NEAR/say?bad-prefetch-${way}">
                    <link rel="preload" as="image" href="NEAR/say?bad-preload-${way}">
                    <link rel="modulepreload" href="NEAR/say?bad-module-${way}">`;
                onload = async () => {
                    const add = () => document.body.appendChild(document.createElement("div"));
                    add().innerHTML = links("inner");
                    add().insertAdjacentHTML("beforeend", links("adjacent"));
                    add().append(document.createRange().createContextualFragment(links("range")));
                    new DOMParser().parseFromString(links("parser"), "text/html");
                    await wait(2000);
                    say("end");
                };</script>"#,
            ),
            (
                "/open",
                "Content-Type: text/html\r\nContent-Security-Policy: default-src 'self'; \
                 script-src 'nonce-a' FAR; img-src 'none'\r\n\
                 Content-Security-Policy-Report-Only: default-src 'none'; script-src 'nonce-a'",
                r#"<link rel="prefetch" href="/say?prefetch">
                <link rel="prefetch" href="FAR/say?prefetch-script">
                <link rel="prefetch" href="NEAR/say?bad-prefetch-near"><body><script nonce="a">SAY
                addEventListener("securitypolicyviolation", event => {
                    const { disposition, blockedURI } = event;
                    if (blockedURI.endsWith("prefetch-inner")) say("violation-" + disposition);
                });
                document.body.innerHTML = `<link rel="prefetch" href="/say?prefetch-inner">`;
                </script>"#,
            ),
        ],
    );
    let expected = [
        "prefetch",
        "prefetch-inner",
        "prefetch-script",
        "violation-report",
    ];
    assert_eq!(said, expected);
}

/// What is in them loads once a page takes it over.
#[test]
#[ignore = "opens a browser window"]
fn documents_without_a_tab_load_nothing() {
    let said = visit(
        "without-tab",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<body><script>SAY
            const parts = name => `<img src="/say?${name}-image">
                <video src="/say?${name}-video" poster="/say?${name}-poster"></video>
                <audio><source src="/say?${name}-audio"></audio>
                <video><track default src="/say?${name}-track"></video>
                <style>@import "/say?${name}-import";</style>
                <link rel="stylesheet" href="/say?${name}-sheet">
                <link rel="preload" as="image" href="/say?${name}-preload">
                <link rel="icon" href="/say?${name}-icon">`;
            const parse = (name, type = "text/html") =>
                new DOMParser().parseFromString(`<html xmlns="http://www.w3.org/1999/xhtml"><body>
                    ${parts(name)}</body></html>`, type);
            onload = async () => {
                parse("bad");
                document.createElement("template").innerHTML = parts("bad");
                document.implementation.createHTMLDocument().body.innerHTML = parts("bad");
                const taken = parse("taken");
                await wait(1000);
                document.body.append(...taken.body.children);
                await wait(2000);
                say("end");
            };</script>"#,
        )],
    );
    let expected = [
        "taken-audio",
        "taken-icon",
        "taken-image",
        "taken-import",
        "taken-poster",
        "taken-preload",
        "taken-sheet",
        "taken-track",
        "taken-video",
    ];
    // Media can ask for a part again.
    let said: std::collections::BTreeSet<_> = said.iter().map(String::as_str).collect();
    assert_eq!(said.into_iter().collect::<Vec<_>>(), expected);
}

/// Another page has kept hold of one that was left, and has it act.
#[test]
#[ignore = "opens a browser window"]
fn a_page_in_the_history_leaves_the_others_alone() {
    let said = visit(
        "left-page",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe name="far" src="FAR/hears"></iframe><iframe name="near" src="/left"></iframe>
                <script>SAY
                onload = async () => {
                    const { post, move } = frames.near;
                    post("shown");
                    await wait(500);
                    frames.near.location = "/next";
                    await wait(1500);
                    post("bad-left");
                    move("OWN/say?bad-moved");
                    await wait(1500);
                    say("next-" + frames.near.location.pathname);
                    // It isn't gone, and can act again when it's shown.
                    history.back();
                    await wait(1500);
                    post("back");
                    await wait(500);
                    move("OWN/say?moved");
                    await wait(1000);
                    say("end");
                };</script>"#,
            ),
            (
                "/left",
                "Content-Type: text/html",
                r#"<script>
                const post = text => parent.frames.far.postMessage(text, "*");
                // By name, it would be the one of the page that is shown.
                const own = location;
                const move = address => own.href = address;
                Object.assign(window, { post, move });</script>"#,
            ),
            ("/next", "Content-Type: text/html", "next"),
            (
                "/hears",
                "Content-Type: text/html",
                r#"<script>onmessage = ({ data }) =>
                    fetch("OWN/say?heard-" + data, { mode: "no-cors" });</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["heard-back", "heard-shown", "moved", "next-/next"]);
}

#[test]
#[ignore = "opens a browser window"]
fn blobs_end_with_their_address_or_their_page() {
    let said = say_in_order(
        "blobs",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><script>SAY
                // Eight of them are as much as a process can have.
                var blob = new Blob([new Uint8Array(64 << 20)]);
                const make = () => URL.createObjectURL(blob);
                const works = url => fetch(url).then(() => "works", () => "fails");
                onload = async () => {
                    const text = new Blob(["abcdef"]);
                    const part = await fetch(URL.createObjectURL(text.slice(1, 3)));
                    say(`text-${await text.text()}-${await part.text()}`);

                    for (let i = 0; i < 9; i++) URL.revokeObjectURL(make());
                    say("ended-" + await works(make()));

                    for (let i = 0; i < 8; i++) {
                        const frame = document.createElement("iframe");
                        frame.src = "/frame";
                        const made = new Promise(done => onmessage = done);
                        document.body.append(frame);
                        await made;
                        frame.remove();
                    }
                    say("frames-" + await works(make()));

                    let last;
                    for (let i = 0; i < 7; i++) last = make();
                    say("many-" + await works(last));
                    say("blob-" + (await blob.slice(0, 5).arrayBuffer()).byteLength);
                    say("end");
                };</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                "<script>URL.createObjectURL(parent.blob); parent.postMessage('')</script>",
            ),
        ],
    );
    assert_eq!(
        said,
        [
            "text-abcdef-bc",
            "ended-works",
            "frames-works",
            "many-fails",
            "blob-5"
        ]
    );
}

/// The frames in the frame are of the site of the page, and arrive just when what is around them goes.
#[test]
#[ignore = "opens a browser window"]
fn a_frame_does_not_end_the_page_around_it() {
    let said = say_in_order(
        "moving-frames",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="FAR/frame"></iframe><script>SAY
                setTimeout(() => { say("alive"); say("end"); }, 20000);</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<body><script>
                const add = () => {
                    const middle = document.createElement("iframe");
                    middle.src = "/middle";
                    document.body.append(middle);
                    setTimeout(() => middle.remove(), 3000);
                };
                setInterval(add, 150);</script>"#,
            ),
            (
                "/middle",
                "Content-Type: text/html",
                r#"<iframe src="OWN/slow"></iframe><script>
                setTimeout(() => location = "about:blank", 950 + Math.random() * 150);</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["alive"]);
}

/// Its page never does anything else again, while a page of the outer site opens in it.
#[test]
#[ignore = "opens a browser window"]
fn a_busy_frame_does_not_hold_up_the_page_around_it() {
    let said = say_in_order(
        "busy-frame",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="FAR/frame" referrerpolicy="no-referrer"></iframe><script>SAY
                setTimeout(() => { say("alive"); say("end"); }, 6000);</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<body><script>onload = () => {
                    const frame = document.createElement("iframe");
                    frame.src = "OWN/slow";
                    document.body.append(frame);
                    setTimeout(() => { for (;;); }, 500);
                };</script>"#,
            ),
            (
                "/slow",
                "Content-Type: text/html",
                r#"<script>SAY
                const around = [...location.ancestorOrigins].join(" ");
                say(around === "FAR null" ? "right" : encodeURIComponent(around));</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["right", "alive"]);
}

/// The page around the frames is only in the history when their pages arrive.
/// The scripts of a page may not run while it's in the history, but it loads when it comes back.
#[test]
#[ignore = "opens a browser window"]
fn a_frame_knows_who_is_around_it_while_that_page_is_in_the_history() {
    let said = say_in_order(
        "left-around",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><script>SAY
                let left = false;
                onpageshow = async () => {
                    if (left) {
                        await wait(1500);
                        return say("end");
                    }
                    left = true;
                    for (const path of ["/slow_closed", "/slow_denied", "/slow_open"]) {
                        const frame = document.createElement("iframe");
                        frame.src = path;
                        document.body.append(frame);
                    }
                    await wait(300);
                    location = "/away";
                };</script>"#,
            ),
            ("/slow_closed", "Location: FAR/closed", ""),
            ("/slow_denied", "Location: FAR/denied", ""),
            ("/slow_open", "Location: FAR/open", ""),
            (
                "/closed",
                "Content-Type: text/html\r\nContent-Security-Policy: frame-ancestors 'none'",
                "<body onload=\"new Image().src = 'OWN/say?shown'\">",
            ),
            (
                "/denied",
                "Content-Type: text/html\r\nX-Frame-Options: DENY",
                "<body onload=\"new Image().src = 'OWN/say?denied'\">",
            ),
            (
                "/open",
                "Content-Type: text/html",
                r#"<body onload="const right = [...location.ancestorOrigins].join() === 'OWN';
                new Image().src = 'OWN/say?' + (right ? 'right' : 'wrong')">"#,
            ),
            (
                "/away",
                "Content-Type: text/html",
                "<script>SAY wait(2500).then(() => history.back());</script>",
            ),
        ],
    );
    assert_eq!(said, ["right"]);
}

#[test]
#[ignore = "opens a browser window"]
fn an_address_moves_nothing_outside_its_frame() {
    let said = say_in_order(
        "targets",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<input id="own"><iframe id="frame" style="margin: 3000px 0"></iframe><script>SAY
                onload = async () => {
                    for (const frame_address of ["FAR/frame", "NEAR/frame"]) {
                        for (const target of ["text", "button", "nothing"]) {
                            own.focus();
                            scrollTo(0, 0);
                            frame.src = frame_address + '#' + target;
                            await new Promise(done => frame.onload = done);
                            await wait(500);
                            say(document.activeElement.id + scrollY);
                        }
                    }
                    say("end");
                };</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<p id="text">Text</p><button id="button">Button</button>"#,
            ),
        ],
    );
    assert_eq!(said, ["own0"; 6]);
}

/// Other systems give it 8 MB or more.
#[test]
#[cfg(windows)]
fn the_first_thread_has_as_much_room_as_the_others() {
    let program = std::fs::read(env!("CARGO_BIN_EXE_rustybrowser")).unwrap();
    let number = |at: usize| u32::from_le_bytes(program[at..at + 4].try_into().unwrap()) as usize;
    // The header says how much Windows reserves.
    let header = number(0x3C);
    assert_eq!(number(header + 24 + 72), 16 << 20);
}

#[test]
#[ignore = "opens a browser window"]
fn huge_gradients_and_deep_effects_can_be_drawn() {
    let said = say_in_order(
        "drawings",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><script>SAY
                const colors = Array(5000).fill(["red", "blue"]).flat().join();
                for (const kind of ["linear", "radial", "conic"]) {
                    for (const space of ["", "in oklch,"]) {
                        const box = document.createElement("div");
                        box.style = `height: 50px; background: ${kind}-gradient(${space} ${colors})`;
                        document.body.append(box);
                    }
                }
                wait(2000).then(async () => { await say("gradients"); location = "/deep"; });
                </script>"#,
            ),
            (
                "/deep",
                "Content-Type: text/html",
                r#"<style>div { mix-blend-mode: multiply; isolation: isolate; filter: invert(1) }</style>
                <body><script>SAY
                let around = document.body;
                for (let i = 0; i < 490; i++) {
                    const box = document.createElement("div");
                    around.append(box);
                    around = box;
                }
                around.textContent = "Text";
                wait(5000).then(() => { say("effects"); say("end"); });
                </script>"#,
            ),
        ],
    );
    assert_eq!(said, ["gradients", "effects"]);
}

/// The worker has started to load when its address ends.
#[test]
#[ignore = "opens a browser window"]
fn a_sandboxed_page_can_start_a_worker_from_a_blob() {
    let said = say_in_order(
        "sandboxed-worker",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe sandbox="allow-scripts" src="/frame"></iframe>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<script>SAY
                const address = URL.createObjectURL(new Blob(["postMessage('works')"]));
                const worker = new Worker(address);
                URL.revokeObjectURL(address);
                worker.onmessage = ({ data }) => { say(data); say("end"); };
                worker.onerror = () => { say("fails"); say("end"); };</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["works"]);
}

/// In the encoding of another page, text can become a script.
#[test]
#[ignore = "opens a browser window"]
fn a_frame_only_has_the_encoding_of_a_page_of_its_own_origin() {
    let said = visit(
        "encoding",
        &[
            (
                "/",
                "Content-Type: text/html; charset=iso-2022-jp",
                r#"<iframe src="/plain?own"></iframe><iframe src="NEAR/plain?near"></iframe>
                <iframe src="/moves"></iframe>
                <script>SAY onload = () => setTimeout(() => say("end"), 2000);</script>"#,
            ),
            ("/moves", "Location: NEAR/plain?moved", ""),
            (
                "/plain",
                "Content-Type: text/html",
                r#"<script>SAY
                const isJapanese = document.characterSet === "ISO-2022-JP";
                say(location.search.slice(1) + "-" + isJapanese);</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["moved-false", "near-false", "own-true"]);
}

/// The new page asks for something from an `http` address.
#[test]
#[ignore = "opens a browser window"]
fn a_new_page_in_a_tab_only_has_its_own_rules_for_insecure_requests() {
    let said = say_in_order(
        "insecure",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: upgrade-insecure-requests",
                r#"<script>onload = () => { location = "FAR/after"; };</script>"#,
            ),
            (
                "/after",
                "Content-Type: text/html",
                r#"<script>SAY say("works"); say("end");</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["works"]);
}

/// Another page on the same site has the address.
#[test]
#[ignore = "opens a browser window"]
fn only_its_own_origin_loads_what_is_behind_a_blob_address() {
    const PAGE: &str = r#"<body><script>SAY
        const load = (from, name, address) => new Promise(done => {
            const element = document.createElement(name);
            element.onload = () => done(say(`${from}-${name}-works`));
            element.onerror = () => done(say(`${from}-${name}-fails`));
            element.rel = "stylesheet";
            element[name === "img" ? "src" : "href"] = address;
            document.body.append(element);
        });
        const image = `<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>`;
        onload = async () => {
            if (parent !== window) return parent.postMessage("", "*");
            const addresses = [[image, "image/svg+xml"], ["a {}", "text/css"]].map(
                ([text, type]) => URL.createObjectURL(new Blob([text], { type })));
            await load("own", "img", addresses[0]);
            await load("own", "link", addresses[1]);
            onmessage = () => frames[0].postMessage(addresses, "*");
            const frame = document.createElement("iframe");
            frame.src = "NEAR/";
            document.body.append(frame);
        };
        onmessage = async ({ data }) => {
            await load("near", "img", data[0]);
            await load("near", "link", data[1]);
            say("end");
        };</script>"#;
    let said = say_in_order("blob-origin", &[("/", "Content-Type: text/html", PAGE)]);
    assert_eq!(
        said,
        [
            "own-img-works",
            "own-link-works",
            "near-img-fails",
            "near-link-fails"
        ]
    );
}

/// The other site is asked first, and by the time it answers, the frame is gone.
#[test]
#[ignore = "opens a browser window"]
fn a_request_with_keepalive_goes_on_after_its_page() {
    let said = visit(
        "keepalive",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="/frame"></iframe><script>SAY
                onmessage = async () => {
                    let heard = "";
                    while (!heard.includes("slow-false") || !heard.includes("slow-true")) {
                        heard = await (await fetch("/heard")).text();
                    }
                    document.querySelector("iframe").remove();
                    await wait(3000);
                    say("end");
                };</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<script>
                for (const keepalive of [true, false]) {
                    fetch("FAR/say?slow-" + keepalive, { keepalive, headers: { "x-own": "1" } });
                }
                parent.postMessage("", "*");</script>"#,
            ),
            (
                "/say",
                "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: x-own",
                "",
            ),
        ],
    );
    assert_eq!(said, ["slow-false", "slow-true", "slow-true"]);
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_that_is_left_does_not_take_its_tab_back() {
    let said = say_in_order(
        "taken-back",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>
                onpagehide = () => open("OWN/say?bad-open", "_self");
                onload = () => setTimeout(() => location = "NEAR/second", 500);</script>"#,
            ),
            (
                "/second",
                "Content-Type: text/html",
                r#"<form action="OWN/say?bad-form" method="post"></form><script>SAY
                say("second");
                onpagehide = () => document.forms[0].submit();
                onload = () => setTimeout(() => location = "OWN/third", 1500);</script>"#,
            ),
            (
                "/third",
                "Content-Type: text/html",
                "<script>SAY say('third'); setTimeout(() => say('end'), 1500);</script>",
            ),
        ],
    );
    assert_eq!(said, ["second", "third"]);
}

#[test]
#[ignore = "opens a browser window"]
fn a_damaged_answer_does_not_end_the_page() {
    let said = say_in_order(
        "damaged",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY
                onload = async () => {
                    const integrity = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
                    await fetch("/damaged", { integrity }).catch(() => say("refused"));
                    const { body } = await fetch("/damaged");
                    await body.cancel();
                    say("cancelled");
                    await wait(3000);
                    say("alive");
                    say("end");
                };</script>"#,
            ),
            (
                "/damaged",
                "Content-Type: text/plain\r\nContent-Encoding: gzip",
                "PAUSEdamaged",
            ),
        ],
    );
    assert_eq!(said, ["refused", "cancelled", "alive"]);
}

/// Nobody gets such a file before all of it has arrived, and its head comes first even then.
#[test]
#[ignore = "opens a browser window"]
fn files_with_the_right_hash_arrive() {
    let said = say_in_order(
        "integrity",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><script>SAY
                const ran = [];
                const done = (name) => () => ran.push(`${name}-loaded`);
                const failed = (name) => () => ran.push(`${name}-refused`);</script>
                <script src="/right" onload="done('right')()" integrity="sha256-QYlyat4FQbVxdUOfHCd8iQgZKooHZ4ReIrGHRAIz+yw="></script>
                <script src="/wrong" onerror="failed('wrong')()" integrity="sha256-QYlyat4FQbVxdUOfHCd8iQgZKooHZ4ReIrGHRAIz+yw="></script>
                <script src="NEAR/right" onerror="failed('other-origin')()" integrity="sha256-QYlyat4FQbVxdUOfHCd8iQgZKooHZ4ReIrGHRAIz+yw="></script>
                <script src="/early-kept" integrity="sha256-kaCFm3NUpUn1BXWdtYOJWOZwFRJK1epLoSx39yO4hDA="></script>
                <script type="module" src="/right" integrity="sha256-QYlyat4FQbVxdUOfHCd8iQgZKooHZ4ReIrGHRAIz+yw="></script>
                <link rel="stylesheet" href="/style" integrity="sha256-iApWoo5C8ay61ZwEIztgs/jDm6buEZy9WDH1vegNqmk=">
                <script>onload = async () => {
                    // The cache still has this one.
                    const again = document.createElement("script");
                    again.integrity = "sha256-kaCFm3NUpUn1BXWdtYOJWOZwFRJK1epLoSx39yO4hDA=";
                    again.src = "/early-kept";
                    await new Promise((done) => { again.onload = done; document.head.append(again); });
                    say(ran.join());
                    say(getComputedStyle(document.body).color.replaceAll(" ", ""));
                    const load = (integrity) => fetch("/text", { integrity }).then((answer) => answer.text());
                    say(await load("sha256-mC2ePrmW9VnmM/TRlN7zdh2Qn1o7ZH0ahR/q1nwyydE="));
                    say(await load("sha256-iApWoo5C8ay61ZwEIztgs/jDm6buEZy9WDH1vegNqmk=").catch(() => "refused"));
                    say("end");
                };</script>"#,
            ),
            (
                "/right",
                "Content-Type: text/javascript",
                "ran.push(\"right\");PAUSE\nran.push(\"still-right\");",
            ),
            (
                "/wrong",
                "Content-Type: text/javascript",
                "ran.push(\"wrong\");",
            ),
            (
                "/early-kept",
                "Content-Type: text/javascript\r\nCache-Control: max-age=600",
                "ran.push(\"kept\");",
            ),
            ("/style", "Content-Type: text/css", "body { color: lime }"),
            ("/text", "Content-Type: text/plain", "text"),
        ],
    );
    let ran = "right,still-right,right-loaded,wrong-refused,other-origin-refused,kept,\
               right,still-right,kept";
    let once = "early-kept from ";
    assert_eq!(said, [once, ran, "rgb(0,255,0)", "text", "refused"]);
}

/// Pages hide texts for screen readers like that.
#[test]
#[ignore = "opens a browser window"]
fn a_polygon_clips_an_element() {
    let said = say_in_order(
        "polygon",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>
                body { margin: 0 }
                #back, p { position: absolute; margin: 0; width: 100px; height: 100px }
            </style>
            <div id="back"></div><p></p><script>SAY
            onload = () => {
                const text = document.querySelector("p");
                const seen = (polygon) => {
                    text.style.clipPath = `polygon(${polygon})`;
                    const places = [[1, 1], [25, 50], [75, 50]];
                    return places.map(([x, y]) => document.elementFromPoint(x, y) == text).join();
                };
                say(seen("0 0, 0 0, 0 0, 0 0"));
                say(seen("0 0, 50% 0, 50px 100%, 0 100%"));
                say(seen("0 0, 100% 0, 100% 100%, 0 100%"));
                say("end");
            };</script>"#,
        )],
    );
    assert_eq!(
        said,
        ["false,false,false", "true,true,false", "true,true,true"]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn a_button_can_be_as_narrow_as_its_longest_word() {
    let said = say_in_order(
        "narrow-button",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<div style="width: 1px">
                <button style="display: flex; font: inherit; padding: 0; border: 0; white-space: normal">
                    <span style="flex-shrink: 10; min-width: 50px">Shop by category</span>
                    <i style="width: 12px; height: 12px"></i>
                </button>
                <u>category</u>
            </div><script>SAY
            onload = () => {
                const width = (name) =>
                    document.querySelector(name).getBoundingClientRect().width;
                const word = Math.max(50, width("u"));
                say(Math.abs(width("button") - word - 12) < 1);
                say("end");
            };</script>"#,
        )],
    );
    assert_eq!(said, ["true"]);
}

/// Some pages of Apple log an element that contains itself, and then try a selector that isn't valid.
#[test]
#[ignore = "opens a browser window"]
fn a_page_goes_on_after_it_logged_what_cannot_be_shown() {
    let said = say_in_order(
        "console",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<body><script>SAY
            const fail = () => { throw new Error("no"); };
            const circle = document.createElement("div");
            circle.me = { circle };
            const nameless = document.createElement("div");
            nameless.toString = fail;
            const values = {
                circle,
                nameless,
                getter: { get name() { return fail(); } },
                keys: new Proxy({}, { ownKeys: fail }),
                source: Object.assign(new Map(), { toSource: fail }),
            };
            onload = async () => {
                for (const [name, value] of Object.entries(values)) {
                    for (const way of ["warn", "dir", "table"]) {
                        console[way](value);
                        try { document.querySelector("a["); } catch (error) {
                            if (error.name !== "SyntaxError") say(`${way}-${error}`);
                        }
                    }
                    await say(name);
                }
                say("end");
            };
            </script>"#,
        )],
    );
    assert_eq!(said, ["circle", "nameless", "getter", "keys", "source"]);
}

/// Drawings in a page are written as XML first, and drawn from that.
#[test]
#[ignore = "opens a browser window"]
fn drawings_in_a_page_become_valid_xml() {
    let said = say_in_order(
        "drawings",
        &[(
            "/",
            "Content-Type: text/html",
            r##"<body><script>SAY
            const own = `xmlns="http://www.w3.org/2000/svg"`;
            const xlink = `xmlns:xlink="http://www.w3.org/1999/xlink"`;
            const drawings = {
                own: `<svg ${own} width="7" height="7"><path/></svg>`,
                xlink: `<svg ${own} ${xlink} width="7" height="7"><use xlink:href="#a"/></svg>`,
                nested: `<svg ${own} width="7" height="7"><svg ${own}><g ${own}/></svg></svg>`,
                both: `<svg width="7" height="7"><use href="#a" xlink:href="#a"/></svg>`,
                languages: `<svg lang="en" xml:lang="en" width="7" height="7"></svg>`,
            };
            onload = async () => {
                for (const [name, drawing] of Object.entries(drawings)) {
                    document.body.innerHTML = drawing;
                    document.body.firstChild.setAttribute("xmlns", "http://www.w3.org/2000/svg");
                    const xml = new XMLSerializer().serializeToString(document.body.firstChild);
                    const image = new Image();
                    const loaded = new Promise(done => image.onload = image.onerror = done);
                    image.src = "data:image/svg+xml," + encodeURIComponent(xml);
                    await loaded;
                    await say(`${name}-${image.naturalWidth}`);
                }
                say("end");
            };
            </script>"##,
        )],
    );
    let expected = ["own-7", "xlink-7", "nested-7", "both-7", "languages-7"];
    assert_eq!(said, expected);
}

/// An animation that waited goes on, also if it isn't the first one of its element, and to its end.
#[test]
#[ignore = "opens a browser window"]
fn all_animations_of_an_element_go_on() {
    let said = say_in_order(
        "animations",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>
            @keyframes move { from { transform: translateY(8px) } }
            @keyframes appear { from { opacity: 0 } }
            p { animation: move 0.1s both, appear 0.1s both }
            .waits { animation-play-state: paused }
            </style><p class="waits">text</p>
            <script>SAY
            onload = () => {
                const text = document.querySelector("p");
                const opacity = () => getComputedStyle(text).opacity;
                const before = opacity();
                text.classList.remove("waits");
                setTimeout(() => say(`${before}-${opacity()}`).then(() => say("end")), 600);
            };
            </script>"#,
        )],
    );
    assert_eq!(said, ["0-1"]);
}

/// Only so many boxes may move or fade without a new display list. Those after them still do.
#[test]
#[ignore = "opens a browser window"]
fn boxes_over_the_limit_still_fade_and_move() {
    let page = r#"<style>
        body { margin: 0; background: lime }
        i { position: absolute; top: 0; width: 1px; height: 1px; animation: wait 60s linear }
        div { position: absolute; width: 200px; height: 400px; top: 100px; background: red }
        #moves { left: 600px; animation: move 60s }
        #fades { left: 0; animation: fade 60s }
        @keyframes wait { from { opacity: 0.4; transform: scale(1) } to { opacity: 0.6; transform: scale(2) } }
        @keyframes move { 0%, 1% { transform: translateX(1px) } 2%, 100% { transform: translateX(-200px) } }
        @keyframes fade { 0%, 1% { opacity: 0.01 } 2%, 100% { opacity: 0.99 } }
        </style><script>SAY
        document.write("<i></i>".repeat(4100), "<div id=fades></div><div id=moves></div>");
        onload = async () => {
            await wait(3000);
            await say(moves.getBoundingClientRect().left);
            say("end");
        };</script>"#;
    let pages = Vec::from([("/", "Content-Type: text/html", page)]).leak();
    let (said, ()) = say_and_look("moving-boxes-limit", pages, |_browser| {
        #[cfg(target_os = "linux")]
        for x in [100, 500] {
            let [blue, green, red] = color_at(_browser, x, 300);
            assert!(
                red > 240 && green < 15 && blue < 15,
                "{red} {green} {blue} at {x}"
            );
        }
    });
    assert_eq!(said, ["400"]);
}

/// It needs a new display list to be shown, but no new layout.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_box_that_blinks_is_hidden_again() {
    const PAGE: &str = r#"<style>
        body { margin: 0; background: lime }
        div { height: 400px; background: red; clip-path: inset(0); animation: blink 40s steps(1) }
        @keyframes blink { 0% { opacity: 0 } 5% { opacity: 1 } 10%, 100% { opacity: 0 } }
        </style><div></div><script>SAY
        onload = async () => {
            await wait(2800);
            await say(getComputedStyle(document.querySelector("div")).opacity);
            await wait(2200);
            say("end");
        };</script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    let (said, color) = say_and_look("blinks", pages, color);
    assert_eq!((&*said, color), (&["1".to_owned()][..], LIME));
}

/// Looking for the element at a point skips boxes that don't reach there. Their contents may stick
/// out of them on all sides, move later, or be scrolled.
#[test]
#[ignore = "opens a browser window"]
fn elements_outside_of_their_parents_are_found() {
    let said = say_in_order(
        "elements-outside",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>
            body { margin: 0; height: 3000px }
            section { position: absolute; left: 200px; width: 50px; height: 50px }
            section * { width: 20px; height: 20px }
            div { height: 0 }
            @keyframes away { to { transform: translate(8000px, 100px) rotate(90deg) } }
            </style>
            <section style="top: 100px"><div><p id="left" style="margin: 0 0 0 -100px"></p></div></section>
            <section style="top: 200px"><div><p id="above" style="margin: -60px 0 0"></p></div></section>
            <section style="top: 300px"><div><p id="float" style="float: left; margin: 90px"></p></div></section>
            <section style="top: 500px"><div><b id="inline" style="margin-left: 150px">text</b></div></section>
            <section style="top: 600px"><div><b><i id="block" style="display: inline-block;
                margin-left: -90px"></i></b></div></section>
            <section style="top: 700px"><div><p id="relative" style="position: relative; left: 300px;
                margin: 0"></p></div></section>
            <section style="top: 800px; overflow: auto"><div style="height: 900px"></div>
                <p id="scrolled" style="margin: 0"></p></section>
            <section style="top: 900px"><div><p id="moved" style="margin: 0"></p></div></section>
            <section style="top: 1000px; overflow: hidden"><p id="cut" style="margin: 0 0 0 100px"></p>
            </section>
            <section style="top: 1100px"><div style="overflow: hidden">
                <p id="absolute" style="position: absolute; left: 120px; margin: 0"></p>
                <p id="fixed" style="position: fixed; left: 500px; top: 20px; margin: 0"></p></div></section>
            <section style="top: 1200px"><div><p id="turned" style="margin: 0;
                transform: rotate(45deg) translate(150px)"></p></div></section>
            <section style="top: 1400px"><div style="perspective: 200px"><p id="deep" style="margin: 0;
                transform: translate3d(150px, 0, -90px) rotateY(40deg)"></p></div></section>
            <section style="top: 1500px"><div><div id="animated" style="animation: away 20s linear">
                <p id="inside" style="margin: 0 0 0 60px"></p></div></div></section>
            <section style="top: 1600px"><div id="spacer"></div><div>
                <p id="pushed" style="margin: 0"></p></div></section>
            <section style="top: 2000px; height: 900px"><div style="position: sticky; top: 50px">
                <p id="sticky" style="margin: 0 0 0 150px"></p></div></section><script>SAY
            const found = id => {
                const element = document.getElementById(id);
                const { left, top, width, height } = element.getBoundingClientRect();
                return document.elementFromPoint(left + width / 2, top + height / 2) === element;
            };
            onload = async () => {
                const ids = ["left", "above", "float", "inline", "block", "relative", "moved", "cut",
                    "absolute", "fixed", "turned", "deep", "inside", "pushed",
                    "sticky"];
                document.getElementById("scrolled").parentNode.scrollTop = 900;
                const all = () => [...ids, "scrolled"].filter(id => {
                    scrollTo(0, document.getElementById(id).getBoundingClientRect().top + scrollY - 200);
                    return !found(id);
                }).join();
                await say(all());
                await wait(300);
                document.getElementById("moved").style.marginLeft = "-150px";
                document.getElementById("left").style.marginLeft = "150px";
                document.getElementById("spacer").style.height = "300px";
                await say(all());
                say("end");
            };
            </script>"#,
        )],
    );
    assert_eq!(said, ["cut", "cut"]);
}

/// While only animations change something, there's no new layout. Scripts still get the places of
/// this moment: of the box itself, of what's in it, and of what scrolls because of it.
#[test]
#[ignore = "opens a browser window"]
fn moving_boxes_are_found_where_they_are() {
    let said = say_in_order(
        "moving-boxes",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>
            body { margin: 0 }
            div { width: 40px; height: 40px }
            b { display: block; width: 10px; height: 10px }
            #moves, #wide { animation: move 20s linear }
            #moves b { animation: sink 20s linear }
            #fades { animation: fade 20s linear }
            #grows { animation: grow 1s steps(1) forwards }
            #scrolls { width: 100px; overflow: auto }
            @keyframes move { to { transform: translateX(20000px) } }
            @keyframes sink { to { transform: translateY(1px) } }
            @keyframes fade { from { opacity: 0.9 } to { opacity: 0.1 } }
            @keyframes grow { from { transform: scale(0) } to { transform: scale(2) } }
            </style>
            <div id="moves"><b></b></div>
            <div id="fades"></div>
            <div id="grows"></div>
            <div id="scrolls"><div id="wide"></div></div>
            <script>SAY
            const [moves, fades, grows, scrolls] =
                ["moves", "fades", "grows", "scrolls"].map(id => document.getElementById(id));
            const frame = () => new Promise(requestAnimationFrame);
            const left = element => element.getBoundingClientRect().left;
            const look = () => {
                const x = left(moves), child = moves.firstChild;
                const place = new DOMMatrix(getComputedStyle(moves).transform).e;
                return {
                    x,
                    width: scrolls.scrollWidth,
                    opacity: getComputedStyle(fades).opacity,
                    fits: Math.abs(place - x) < 1 && Math.abs(left(child) - x) < 1 &&
                        document.elementFromPoint(x + 5, 5) === child &&
                        document.elementFromPoint(x + 30, 5) === moves &&
                        document.elementFromPoint(x - 5, 5) !== moves,
                };
            };
            onload = async () => {
                await wait(100);
                const seen = [], hidden = grows.getBoundingClientRect().width;
                for (let count = 0; count < 20; count++) {
                    await frame();
                    if (innerWidth > left(moves) + 40) seen.push(look());
                }
                const goesOn = seen.every((now, index) => {
                    const last = seen[index - 1];
                    return !last || now.x > last.x && now.width > last.width &&
                        now.opacity < last.opacity;
                });
                await say(`${seen.length > 2}-${goesOn}-${seen.every(({ fits }) => fits)}`);
                await wait(1500);
                const { left: side, width } = grows.getBoundingClientRect();
                await say(`${hidden}-${side}-${width}`);
                say("end");
            };
            </script>"#,
        )],
    );
    assert_eq!(said, ["true-true-true", "0--20-80"]);
}

/// The parts of a drawing have no boxes, which used to end their animations after the first frame.
#[test]
#[ignore = "opens a browser window"]
fn parts_of_a_drawing_are_animated() {
    let said = say_in_order(
        "drawing-animations",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>
            @keyframes appear { from { opacity: 0 } to { opacity: 1 } }
            g { animation: appear 0.3s forwards }
            path { fill: rgb(1, 0, 0); transition: fill 0.3s }
            .other path { fill: rgb(0, 2, 0) }
            </style><svg viewBox="0 0 9 9"><g><path d="M0 0h9v9H0z" /></g></svg>
            <script>SAY
            onload = async () => {
                const [svg, group, path] = ["svg", "g", "path"].map(name => document.querySelector(name));
                let cancelled = 0;
                document.addEventListener("animationcancel", () => cancelled++);
                document.addEventListener("transitioncancel", () => cancelled++);
                const opacity = () => getComputedStyle(group).opacity;
                const fill = () => getComputedStyle(path).fill.replace(/[^0-9]+/g, "-");
                for (let i = 0; i < 100 && opacity() !== "1"; i++) await wait(100);
                svg.classList.add("other");
                for (let i = 0; i < 100 && fill() !== "-0-2-0-"; i++) await wait(100);
                await say(`${opacity()}${fill()}${cancelled}`);
                say("end");
            };
            </script>"#,
        )],
    );
    assert_eq!(said, ["1-0-2-0-0"]);
}

/// Only on Windows, because the other machines that test this have less memory.
#[cfg(windows)]
#[test]
#[ignore = "opens a browser window"]
fn too_many_frames_keep_nobody_on_a_page() {
    let said = visit(
        "too-many-processes",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><script>SAY
                for (let i = 0; i < 205; i++) {
                    const frame = document.createElement("iframe");
                    frame.sandbox = "allow-scripts";
                    frame.src = "/apart";
                    document.body.append(frame);
                }
                // Without this, the frames that get no process would hold it back forever.
                onload = () => say("loaded").then(() => wait(500)).then(() => location = "FAR/next");
                </script>"#,
            ),
            (
                "/apart",
                "Content-Type: text/html",
                "<script>SAY say('apart')</script>",
            ),
            (
                "/next",
                "Content-Type: text/html",
                "<script>SAY say('end')</script>",
            ),
        ],
    );
    // The page itself has the other process.
    assert_eq!(said[..199], ["apart"; 199]);
    assert_eq!(said[199..], ["loaded"]);
}

/// Each sandboxed frame gets a process of its own, and nobody waits while those start.
#[test]
#[ignore = "opens a browser window"]
fn other_frames_do_not_wait_for_new_processes() {
    let said = say_in_order(
        "many-processes",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><script>SAY
                const frames = [...Array(20).fill("/apart"), "/together"].map(address => {
                    const frame = document.createElement("iframe");
                    if (address === "/apart") {
                        frame.sandbox = "allow-scripts";
                    }
                    frame.src = address;
                    const loaded = new Promise(done => frame.onload = done);
                    document.body.append(frame);
                    return loaded;
                });
                Promise.all(frames).then(() => wait(500)).then(() => say("end"));
                </script>"#,
            ),
            (
                "/apart",
                "Content-Type: text/html",
                "<script>SAY say('apart')</script>",
            ),
            (
                "/together",
                "Content-Type: text/html",
                "<script>SAY say('together')</script>",
            ),
        ],
    );
    assert_eq!(said.len(), 21);
    let place = said.iter().position(|said| said == "together").unwrap();
    assert!(place < 10, "it came after {place} others");
}

/// The new width is for the whole page, not only for what is around the change.
#[test]
#[ignore = "opens a browser window"]
fn a_page_with_a_changed_drawing_gets_its_new_size() {
    let said = say_in_order(
        "drawing-resized",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="/frame" width="300" style="border: 0"></iframe><script>SAY
                onload = async () => {
                    await wait(500);
                    document.querySelector("iframe").width = 200;
                };
                </script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<style>body { margin: 0 } div { position: absolute; left: 0; right: 0 }</style>
                <p>text</p><div><svg width="9" height="9"><g></g></svg></div><script>SAY
                const [text, box] = ["p", "div"].map(name => document.querySelector(name));
                const sizes = () => `${text.offsetWidth}-${box.offsetWidth}`;
                onload = async () => {
                    await say(sizes());
                    onresize = async () => {
                        document.querySelector("g").setAttribute("fill", "red");
                        await say(sizes());
                        await wait(500);
                        await say(sizes());
                        say("end");
                    };
                };
                </script>"#,
            ),
        ],
    );
    assert_eq!(said, ["300-300", "200-200", "200-200"]);
}

/// Style sheets can't use it yet, so they mustn't be told that they can.
#[test]
#[ignore = "opens a browser window"]
fn scripts_find_elements_with_has() {
    let said = say_in_order(
        "has",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<p>text</p><i><u></u></i><i></i>
            <script>SAY
            addEventListener("unhandledrejection", () => say("end"));
            onload = async () => {
                const find = selector => document.querySelectorAll(selector).length;
                const inner = document.querySelector("u");
                await say(`${find("i:has(u)")}-${find("i:has(> b)")}-${find("p:has(+ i)")}`);
                await say(`${inner.closest(":has(> u)").tagName}-${inner.matches(":has(*)")}`);
                await say(`${CSS.supports("selector(:has(u))")}`);
                say("end");
            };
            </script>"#,
        )],
    );
    let expected = ["1-0-1", "I-false", "false"];
    assert_eq!(said, expected);
}

/// Pages stop if they can't ask for it.
#[test]
#[ignore = "opens a browser window"]
fn the_screen_has_an_orientation() {
    let said = say_in_order(
        "orientation",
        &[(
            "/",
            "Content-Type: text/html",
            r#"
            <script>SAY
            addEventListener("unhandledrejection", () => say("end"));
            onload = async () => {
                const { type, angle } = screen.orientation;
                await say(`${type}-${angle}-${screen.orientation === screen.orientation}`);
                await say(await screen.orientation.lock("any").catch(error => error.name));
                say("end");
            };
            </script>"#,
        )],
    );
    let expected = ["landscape-primary-0-true", "NotSupportedError"];
    assert_eq!(said, expected);
}

/// It has to look as if it weren't there. Pages compare values with it.
#[test]
#[ignore = "opens a browser window"]
fn document_all_looks_undefined() {
    let said = say_in_order(
        "document-all",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<p id="row">text</p>
            <script>SAY
            onload = async () => {
                const all = document.all;
                await say(`${typeof all}-${!all}-${all == null}-${all === undefined}`);
                await say(`${all?.length === document.querySelectorAll("*").length}`);
                await say(`${all?.item(0).tagName}-${all?.namedItem("row").id}-${all?.item(999)}`);
                say("end");
            };
            </script>"#,
        )],
    );
    let expected = ["undefined-true-true-false", "true", "HTML-row-null"];
    assert_eq!(said, expected);
}

/// Callbacks for idle time wait for the page to be done, and share out short stretches of time.
#[test]
#[ignore = "opens a browser window"]
fn idle_callbacks_run_when_a_page_has_time() {
    let said = say_in_order(
        "idle",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<script>SAY
            let order = [];
            const sayOrder = () => say(order.splice(0).join("-"));
            addEventListener("error", () => order.push("error"));
            onload = async () => {
                await new Promise(done => {
                    requestIdleCallback(deadline => {
                        const left = deadline.timeRemaining();
                        const end = performance.now() + left;
                        const coarse = Math.round(left * 10) / 10 === left;
                        order.push(deadline.didTimeout, left >= 0 && left <= 50 && coarse);
                        requestIdleCallback(() => {
                            order.push("inside", performance.now() > end - 1);
                            done();
                        });
                        cancelIdleCallback(unwanted);
                        throw new Error("no");
                    });
                    const cancelled = requestIdleCallback(() => order.push("cancelled"));
                    requestIdleCallback(() => order.push("second"));
                    const unwanted = requestIdleCallback(() => order.push("unwanted"));
                    cancelIdleCallback(cancelled);
                    cancelIdleCallback(12345);
                });
                await sayOrder();

                await new Promise(done => {
                    const { port1, port2 } = new MessageChannel();
                    let busy = true;
                    const work = () => {
                        if (!busy) return;
                        port2.postMessage(0);
                        const end = performance.now() + 10;
                        while (performance.now() < end);
                    };
                    port1.onmessage = () => {
                        port1.onmessage = work;
                        work();
                        requestIdleCallback(deadline => {
                            order.push("patient", deadline.didTimeout);
                            done();
                        });
                        requestIdleCallback(deadline => {
                            order.push("late", deadline.didTimeout, deadline.timeRemaining());
                            busy = false;
                        }, { timeout: 200 });
                    };
                    port2.postMessage(0);
                });
                await sayOrder();

                const move = () => requestAnimationFrame(move);
                move();
                await wait(200);
                await new Promise(done => requestIdleCallback(deadline => {
                    order.push("moving", deadline.timeRemaining() < 17);
                    done();
                }));
                await sayOrder();
                say("end");
            };
            </script>"#,
        )],
    );
    let expected = [
        "false-true-error-second-inside-true",
        "late-true-0-patient-false",
        "moving-true",
    ];
    assert_eq!(said, expected);
}

/// What comes after a script loads while the page waits for it, and still runs in order.
#[test]
#[ignore = "opens a browser window"]
fn scripts_load_at_the_same_time_and_run_in_order() {
    const SCRIPT: &str = "Content-Type: text/javascript\r\nCache-Control: max-age=60";
    let said = say_in_order(
        "early-loads",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY</script>
                <script src="/early-slow-1"></script>
                <script src="/early-slow-2"></script>
                <script src="/early-slow-3"></script>
                <link rel="stylesheet" href="/early-style">
                <script>say("end")</script>"#,
            ),
            ("/early-slow-1", SCRIPT, "say('ran-1')"),
            ("/early-slow-2", SCRIPT, "say('ran-2')"),
            ("/early-slow-3", SCRIPT, "say('ran-3')"),
            (
                "/early-style",
                "Content-Type: text/css\r\nCache-Control: max-age=60",
                "p { color: red }",
            ),
        ],
    );
    let (asked, ran) = said.split_at(said.len().min(4));
    let mut asked = asked.to_vec();
    asked.sort();
    let expected = [
        "early-slow-1 from ",
        "early-slow-2 from ",
        "early-slow-3 from ",
        "early-style from ",
    ];
    assert_eq!(asked, expected, "{said:?}");
    // What was asked for early isn't asked for again.
    assert_eq!(ran, ["ran-1", "ran-2", "ran-3"]);
}

/// The page comes to the second script long before its server answers.
#[test]
#[ignore = "opens a browser window"]
fn a_script_that_is_on_its_way_is_not_asked_for_again() {
    const SCRIPT: &str = "Content-Type: text/javascript\r\nCache-Control: max-age=60";
    let mut said = say_in_order(
        "early-on-its-way",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY</script>
                <script src="/early-1"></script>
                <script src="/early-slower-2"></script>
                <script>say("end")</script>"#,
            ),
            ("/early-1", SCRIPT, "say('ran-1')"),
            ("/early-slower-2", SCRIPT, "say('ran-2')"),
        ],
    );
    said.sort();
    let expected = ["early-1 from ", "early-slower-2 from ", "ran-1", "ran-2"];
    assert_eq!(said, expected);
}

/// The address has a letter that depends on the encoding of the page.
#[test]
#[ignore = "opens a browser window"]
fn a_script_has_one_address_in_any_encoding() {
    const SCRIPT: &str = "Content-Type: text/javascript\r\nCache-Control: max-age=60";
    let mut said = say_in_order(
        "early-encoding",
        &[
            (
                "/",
                "Content-Type: text/html; charset=windows-1252",
                r#"<script>SAY</script><script src="/early-slow"></script>
                <script src="/early?&auml;"></script><script>say("end")</script>"#,
            ),
            ("/early-slow", SCRIPT, ""),
            ("/early", SCRIPT, "say('ran')"),
        ],
    );
    said.sort();
    assert_eq!(said, ["early-slow from ", "early?%E4 from ", "ran"]);
}

/// The server has two versions of the script, and has to confirm both on each page.
#[test]
#[ignore = "opens a browser window"]
fn each_version_of_a_script_is_confirmed() {
    const SCRIPTS: &str = r#"<script>SAY</script>
        <script defer src="/early-slow" referrerpolicy="origin"></script>
        <script defer src="/early-slow" referrerpolicy="no-referrer"></script>"#;
    let first = format!(r#"{SCRIPTS}<script>onload = () => location = "/again"</script>"#);
    let second = format!(r#"{SCRIPTS}<script>onload = () => say("end")</script>"#);
    let mut said = say_in_order(
        "early-versions",
        &*vec![
            ("/", "Content-Type: text/html", &*first.leak()),
            ("/again", "Content-Type: text/html", &*second.leak()),
            (
                "/early-slow",
                "Content-Type: text/javascript\r\nCache-Control: no-cache\r\nETag: \"1\"\r\n\
                 Vary: Referer",
                "",
            ),
        ]
        .leak(),
    );
    said.sort();
    let [plain, hidden] = ["early-slow from ", "early-slow from nowhere"];
    assert_eq!(said, [plain, plain, hidden, hidden]);
}

/// Every script makes the parser wait, and looks for others in what follows. That ends at a drawing.
#[test]
#[ignore = "opens a browser window"]
fn many_scripts_before_a_drawing_do_not_read_all_that_follows() {
    const SCRIPT: &str = "Content-Type: text/javascript\r\nCache-Control: max-age=60";
    let scripts = r#"<script src="/quick"></script>"#.repeat(300);
    let page = |then: &str, text: &str| -> &'static str {
        let page = format!(
            r#"<script>SAY</script><script src="/slower"></script><script>
            const start = Date.now();</script>{scripts}<script>
            say(Date.now() - start).then(() => {then});</script><svg></svg><template>{text}</template>"#
        );
        page.leak()
    };
    let text = "<b>text</b>".repeat(300_000);
    let pages = [
        (
            "/",
            "Content-Type: text/html",
            page("{ location = '/long'; }", ""),
        ),
        (
            "/long",
            "Content-Type: text/html",
            page("say('end')", &text),
        ),
        // It isn't kept, so that both pages have arrived before their scripts run.
        ("/slower", "Content-Type: text/javascript", ""),
        ("/quick", SCRIPT, ""),
    ];
    let said = say_in_order("many-scripts", pages.to_vec().leak());
    let times: Vec<u32> = said.iter().filter_map(|time| time.parse().ok()).collect();
    println!("300 scripts took {times:?} ms");
    let [short, long] = times[..] else {
        panic!("{said:?}")
    };
    // Other tests run beside this one, and reading all of it takes far longer.
    assert!(long < 5 * short + 3000, "{times:?} ms");
}

/// The server has to confirm the second script on each page, which is long after the page needs it.
#[test]
#[ignore = "opens a browser window"]
fn a_script_is_only_confirmed_once_for_a_page() {
    let mut said = say_in_order(
        "early-confirmed",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY</script><script src="/early-slower"></script>
                <script>ran.then(() => location = "/again")</script>"#,
            ),
            (
                "/again",
                "Content-Type: text/html",
                r#"<script>SAY</script><script src="/early"></script>
                <script src="/early-slower"></script><script>say("end")</script>"#,
            ),
            ("/early", "Content-Type: text/javascript", ""),
            (
                "/early-slower",
                "Content-Type: text/javascript\r\nCache-Control: no-cache\r\nETag: \"1\"",
                "ran = say('ran')",
            ),
        ],
    );
    said.sort();
    let expected = [
        "early from again",
        "early-slower from ",
        "early-slower from again",
        "ran",
        "ran",
    ];
    assert_eq!(said, expected);
}

/// The second request for the script waits for the first one, which gets no answer.
#[test]
#[ignore = "opens a browser window"]
fn a_script_still_runs_if_its_early_load_fails() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<script src="/slow.js"></script><script src="/fails-at-first-early.js"></script>
            <script>say("end")</script>"#,
        ),
        ("/slow.js", "Content-Type: text/javascript", "SAY"),
        (
            "/fails-at-first-early.js",
            "Content-Type: text/javascript",
            "say('ran');",
        ),
    ];
    let early = "fails-at-first-early.js from ";
    assert_eq!(say_in_order("early-fails", pages), [early, early, "ran"]);
}

#[test]
#[ignore = "opens a browser window"]
fn webp_pictures_are_asked_for_and_shown() {
    // Lossy, lossless, moving, and cut off.
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><body><script>SAY
const pictures = [
    "UklGRkAAAABXRUJQVlA4IDQAAAAQAwCdASoUAAoAPtFUo0uoJKMhsAgBABoJQBdl0AAQNgAA/uuOX6+ZZwv5/jebzWrKWgAA",
    "UklGRhwAAABXRUJQVlA4TA8AAAAvE0ACEAdQwIgCBiKi/wEA",
    "UklGRoQAAABXRUJQVlA4WAoAAAACAAAAEwAACQAAQU5JTQYAAAAAAAAAAABBTk1GKAAAAAAAAAAAABMAAAkAAGQAAAJWUDhMDwAAAC8TQAIAB1DAiP4HIqL/AQBBTk1GKAAAAAAAAAAAABMAAAkAAGQAAABWUDhMDwAAAC8TQAIABxDR//4HIqL/AQA=",
    "UklGRkAAAABXRUJQVlA4IDQAAAAQAwCdASoUAAoAPtFUo0uoJKMh",
];
const show = address => new Promise(done => {
    const picture = new Image();
    picture.onload = () => done(picture.naturalWidth + "x" + picture.naturalHeight);
    picture.onerror = () => done("broken");
    picture.src = address;
    document.body.append(picture);
});
(async () => {
    const seen = [];
    for (const picture of pictures) seen.push(await show("data:image/webp;base64," + picture));
    await show("/accepts-what.webp");
    say(seen.join("-"));
    say("end");
})();
</script>"#,
    )];
    assert_eq!(
        say_in_order("webp", pages),
        [
            "image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5",
            "20x10-20x10-20x10-broken"
        ]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn ended_animations_leave_no_values() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><style>@keyframes go { from, to { color: #010101 } }
p { color: #020202 } .paused { animation: go 9s paused } .done { animation: go 1ms forwards }</style>
<p class="paused">1<p class="done">2<script>SAY
const colors = () => [...document.querySelectorAll("p")].map(p => getComputedStyle(p).color);
onload = async () => {
    await new Promise(done => setTimeout(done, 300));
    const before = colors();
    document.querySelectorAll("p").forEach(p => p.className = "");
    say([...before, ...colors()].join("_").replace(/[^\w]/g, ""));
    say("end");
};
</script>"#,
    )];
    assert_eq!(
        say_in_order("ended-animations", pages),
        ["rgb111_rgb111_rgb222_rgb222"]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn new_style_sheets_in_a_shadow_tree_count() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><div id="host"></div><script>SAY
onload = () => {
    const root = host.attachShadow({ mode: "open" });
    root.innerHTML = "<style>p { color: #010101 }</style><p>1</p>";
    const color = () => getComputedStyle(root.lastChild).color.replace(/[^\w]/g, "");
    const seen = [color()];
    const [first] = root.children;
    first.textContent = "p { color: #020202 }";
    seen.push(color());
    first.media = "(max-width: 1px)";
    seen.push(color());
    const second = document.createElement("style");
    second.textContent = "p { color: #030303 }";
    root.prepend(second);
    seen.push(color());
    second.remove();
    seen.push(color());
    say(seen.join("_"));
    say("end");
};
</script>"#,
    )];
    assert_eq!(
        say_in_order("shadow-sheets", pages),
        ["rgb111_rgb222_rgb000_rgb333_rgb000"]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn changes_beside_a_new_style_sheet_show() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><style>.new { color: #010101 }</style><style id="other"></style><main><section><p>1</p><p>2</p></section></main>
<script>SAY
onload = () => {
    const texts = [...document.querySelectorAll("p")];
    const color = element => getComputedStyle(element).color.replace(/[^\w]/g, "");
    const seen = texts.map(text => {
        color(text);
        text.className = "new";
        // Nothing around it changes, because the head isn't shown.
        other.textContent = ".none { color: red }";
        return color(text);
    });
    say(seen.join("_"));
    say("end");
};
</script>"#,
    )];
    assert_eq!(say_in_order("beside-sheets", pages), ["rgb111_rgb111"]);
}

/// A new style sheet only restyles what it may apply to. The result has to be the same as if the whole
/// page was restyled, which a change inside of a sheet still does.
#[test]
#[ignore = "opens a browser window"]
fn new_style_sheets_restyle_all_that_they_apply_to() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><style id="last">.none { color: red }</style>
<body><div id="one" class="a b"><p class="c">1</p><p title="t">2</p><section><b class="d">3</b></section></div>
<div class="b"><p>4</p><i class="c d">5</i><ul><li>6<li class="a">7</ul></div>
<div class="moves">8</div><input disabled><div id="host"></div><div class="later">9</div>
<script>SAY
host.attachShadow({ mode: "open" }).innerHTML = "<p part='inner' class='c'>10</p><slot></slot>";
const parts = ["color", "width", "content", "display", "animationName", "marginTop", "zIndex"];
const look = () => [...document.querySelectorAll("html, body, body *"), host.shadowRoot.firstChild].map(element =>
    [undefined, "::before"].map(pseudo => {
        const style = getComputedStyle(element, pseudo);
        return parts.map(part => style[part]).join();
    }).join()).join("|");
const sheets = [
    ".c { color: blue }", "div#one .d { color: green }", ".b > p { margin-top: 3px }",
    ".a ~ .b i { color: teal }", "p + p { width: 40px }", "[title] { z-index: 4 }",
    ":not(.a) { margin-top: 1px }", "li:nth-child(2) { color: pink }", ".c::before { content: 'x' }",
    "@media (min-width: 1px) { .d { width: 9px } }", "@media (max-width: 1px) { .d { width: 8px } }",
    ".moves { animation: go 9s paused }", "@keyframes go { from { color: gold } }",
    "::part(inner) { color: lime }", "div#host { color: navy }", ":root { --x: 7px; color: brown }",
    ".later { width: var(--x) }", "@layer low { .c { z-index: 1 } }", ".a, input:disabled { z-index: 2 }",
    "@supports (color: red) { ul .a { color: olive } }", ".b { display: none }", ":is(.b, .z) { width: 3px }",
    ".c { color: red !important }", "div { .c & { color: red } i { z-index: 5 } }",
];
const wrong = [];
const check = what => {
    const now = look();
    last.sheet.insertRule(".none { }");
    if (now !== look()) wrong.push(what);
    return now;
};
(async () => {
    const before = check("start");
    let changes = 0, elements = [];
    for (const [index, text] of sheets.entries()) {
        const old = look();
        let element = document.createElement(index % 2 ? "style" : "link");
        if (index % 2) {
            element.textContent = text;
        } else {
            element.rel = "stylesheet";
            element.href = "data:text/css," + encodeURIComponent(text);
        }
        const loaded = new Promise(done => element.onload = done);
        // Some come before others.
        if (index % 3) document.head.append(element); else document.head.prepend(element);
        await loaded;
        changes += check("add " + text) !== old;
        elements.push(element);
    }
    elements[4].disabled = true;
    check("disable");
    elements[4].disabled = false;
    check("enable");
    for (const [index, element] of elements.entries()) {
        element.remove();
        check("remove " + sheets[index]);
    }
    if (look() !== before) wrong.push("end");
    say(encodeURIComponent(wrong.join(" / ")) + ";" + (changes > 18));
    say("end");
})();
</script>"#,
    )];
    assert_eq!(say_in_order("new-sheets", pages), [";true"]);
}

#[test]
#[ignore = "opens a browser window"]
fn style_sheets_change_old_pages_and_resized_frames() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<iframe src="/frame" width="900"></iframe><p class="Big" id="One">1<script>SAY
const color = element => getComputedStyle(element).color;
const add = text => {
    const style = document.createElement("style");
    style.textContent = text;
    document.head.append(style);
    return color(One);
};
onload = async () => {
    color(One);
    const old = [add(".big { color: #010101 }"), add("p#ONE { color: #020202 }")];
    const { document: inner, onceNarrow } = document.querySelector("iframe").contentWindow;
    const wide = color(inner.body);
    document.querySelector("iframe").width = 300;
    await onceNarrow;
    say([document.compatMode, ...old, wide, color(inner.body)].join("_").replace(/[^\w]/g, ""));
    say("end");
};
</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<!DOCTYPE html><html style="color: #040404"><style>@media (min-width: 800px) { .wide { color: #030303 } }</style>
<body class="wide"><script>
var onceNarrow = new Promise(done => onresize = () => {
    document.querySelector("style").remove();
    done();
});
</script>"#,
        ),
    ];
    assert_eq!(
        say_in_order("old-pages", pages),
        ["BackCompat_rgb111_rgb222_rgb333_rgb444"]
    );
}

/// The styles of elements without boxes are kept, but only until something changes them.
#[test]
#[ignore = "opens a browser window"]
fn styles_of_hidden_elements_are_quick_and_right() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><style id="sheet">
.outer { color: rgb(0, 0, 1) } .inner { color: rgb(0, 0, 2) } .inner:first-child { color: rgb(0, 0, 3) }
:checked + .inner { color: rgb(0, 0, 4) } [data-x] .inner { color: rgb(0, 0, 5) !important }
</style><body><div id="hidden" style="display: none"><div id="outer"><p id="inner">Text</p></div></div>
<div id="deep" style="display: none"></div>
<div style="display: none"><div style="display: flex"><div style="display: contents"><b id="first"></b><b id="second"></b></div></div></div>
<script>SAY
const seen = [], look = () => seen.push(getComputedStyle(inner).color.match(/(\d+)\)/)[1]);
onload = () => {
    look(); look();
    outer.className = "outer"; look();
    inner.className = "inner"; look();
    const box = document.createElement("input");
    box.type = "checkbox";
    inner.before(box); look();
    box.checked = true; look();
    box.remove(); look();
    hidden.dataset.x = ""; look();
    delete hidden.dataset.x; look();
    sheet.sheet.insertRule('#inner { color: rgb(0, 0, 6) }'); look();
    inner.style.color = "rgb(0, 0, 7)"; look();
    inner.style.color = ""; look();
    hidden.style.display = "block"; look();
    hidden.style.display = "none"; look();
    sheet.disabled = true; look();
    say(seen.join("-"));
    // What the first one needs is kept for the second one.
    say([first, second].map(it => getComputedStyle(it).display).join());

    let last = deep;
    for (let i = 0; i < 300; i++) last = last.appendChild(document.createElement("div"));
    // The quickest of five, because the computer may be busy for a while.
    const ask = element => Math.min(...Array.from({ length: 5 }, () => {
        const start = performance.now();
        for (let i = 0; i < 300; i++) getComputedStyle(element).color;
        return performance.now() - start;
    }));
    const [one, many] = [ask(deep), ask(last)];
    // Looking for the page around 300 elements takes a little, and working out their styles far longer.
    say(many < 50 * one ? "quick" : `${one} and ${many} ms`);
    say("end");
};
</script>"#,
    )];
    assert_eq!(
        say_in_order("hidden-styles", pages),
        ["0-0-1-3-2-4-3-5-3-6-7-6-6-6-0", "block,block", "quick"]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn new_style_sheets_leave_the_rest_of_the_page_alone() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><style id="last">.none { color: red }</style><body><script>SAY
document.write("<div><p class=a>1<b>2</b></p><p class=b>3<i>4</i></p></div>".repeat(4000));
const time = change => Math.min(...Array.from({ length: 12 }, (_, i) => {
    const start = performance.now();
    change(i);
    document.body.offsetHeight;
    return performance.now() - start;
}));
onload = () => {
    document.body.offsetHeight;
    const all = time(() => last.sheet.insertRule(".none { }"));
    const few = time(i => {
        const style = document.createElement("style");
        style.textContent =
            `.not-here-${i} { color: red } @keyframes not-here-${i} { from { color: red } }`;
        document.head.append(style);
    });
    say(few * 2 < all ? "quick" : `${few} and ${all} ms`);
    say("end");
};
</script>"#,
    )];
    assert_eq!(say_in_order("few-restyles", pages), ["quick"]);
}

/// Asking for a size does less than asking for a place, in any order.
#[test]
#[ignore = "opens a browser window"]
fn sizes_and_places_are_right_after_each_change() {
    let said = say_in_order(
        "sizes-and-places",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0; height: 5000px } p { margin: 0; height: 100px }
            div { width: 100px; height: 50px; position: sticky; top: 0 } p + div + p { width: 10px; scale: 2 }</style>
            <p></p><div></div><p></p><script>SAY
            const [above, box] = ["p", "div"].map(name => document.querySelector(name));
            const size = () => [box.offsetWidth, box.offsetHeight], place = () => [box.offsetLeft, box.offsetTop];
            onload = async () => {
                const scaled = document.querySelector("div + p");
                const got = [scaled.offsetWidth, scaled.getBoundingClientRect().width, size(), place()];
                box.style.width = "150px";
                got.push(size(), box.getBoundingClientRect().width);
                scrollTo(0, 400);
                above.style.height = "200px";
                got.push(size(), box.getBoundingClientRect().top);
                box.style.display = "none";
                got.push(size());
                await say(got.flat().join("-"));
                say("end");
            };
            </script>"#,
        )],
    );
    assert_eq!(said, ["10-20-100-50-0-100-150-50-150-150-50-0-0-0"]);
}

#[test]
#[ignore = "opens a browser window"]
fn only_html_pages_load_scripts_early() {
    const TEXT: &str = r#"<html xmlns="http://www.w3.org/1999/xhtml">
        <script src="/early-slower"></script><script src="/early"></script></html>"#;
    let said = visit(
        "early-kinds",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY
                for (const kind of ["html", "json", "text", "xml", "xhtml"])
                    for (const end of ["", "-nosniff"])
                        document.write(`<iframe src="/${kind}${end}"></iframe>`);
                wait(3000).then(() => say("end"));
                </script>"#,
            ),
            ("/html", "Content-Type: text/html", TEXT),
            (
                "/html-nosniff",
                "Content-Type: text/html\r\nX-Content-Type-Options: nosniff",
                TEXT,
            ),
            ("/json", "Content-Type: application/json", TEXT),
            (
                "/json-nosniff",
                "Content-Type: application/json\r\nX-Content-Type-Options: nosniff",
                TEXT,
            ),
            ("/text", "Content-Type: text/plain", TEXT),
            (
                "/text-nosniff",
                "Content-Type: text/plain\r\nX-Content-Type-Options: nosniff",
                TEXT,
            ),
            ("/xml", "Content-Type: text/xml", TEXT),
            (
                "/xml-nosniff",
                "Content-Type: text/xml\r\nX-Content-Type-Options: nosniff",
                TEXT,
            ),
            ("/xhtml", "Content-Type: application/xhtml+xml", TEXT),
            (
                "/xhtml-nosniff",
                "Content-Type: application/xhtml+xml\r\nX-Content-Type-Options: nosniff",
                TEXT,
            ),
        ],
    );
    // Pages of the other kinds that run scripts wait for each of them.
    let expected = [
        "early from html",
        "early from html-nosniff",
        "early-slower from html",
        "early-slower from html-nosniff",
        "early-slower from xhtml",
        "early-slower from xhtml-nosniff",
        "early-slower from xml",
        "early-slower from xml-nosniff",
    ];
    assert_eq!(said, expected);
}

/// Every page waits for its first script here, so all that is asked for after it is asked for early.
#[test]
#[ignore = "opens a browser window"]
fn early_loads_follow_the_rules_of_the_page() {
    const POLICY: &str = "Content-Type: text/html\r\nContent-Security-Policy: \
         script-src OWN/early-slower 'nonce-good'; style-src 'none'";
    let said = visit(
        "early-rules",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<script>SAY
                const pages = ["policy", "nonces", "inherits", "policy-first", "policy-later", "base-first",
                    "base-later", "referrer-first", "referrer-later", "skips", "drawing",
                    "writes-policy", "writes-comment"];
                for (const page of pages) document.write(`<iframe src="/${page}"></iframe>`);
                wait(3000).then(() => say("end"));
                </script>"#,
            ),
            (
                "/policy",
                POLICY,
                r#"<script src="/early-slower"></script>
                <script src="/early-wrong"></script>
                <script src="/early-right" nonce="good"></script>
                <link rel="stylesheet" href="/early-wrong-style">"#,
            ),
            (
                "/nonces",
                "Content-Type: text/html\r\nContent-Security-Policy: \
                 script-src OWN/early-slower 'nonce-good'; style-src 'nonce-good'",
                r#"<script src="/early-slower"></script>
                <script src="/early-wrong-1" nonce="good" title="<SCRIPT"></script>
                <script src="/early-wrong-2" nonce="good" <style></script>
                <script src="/early-wrong-3" nonce="good" nonce="good"></script>
                <link rel="stylesheet" href="/early-wrong-4" nonce="good" nonce="good">
                <link rel="stylesheet" href="/early-wrong-5">
                <link rel="stylesheet" href="/early-wrong-6" nonce="bad">
                <link rel="stylesheet" href="/early-right-style" nonce="good">
                <script src="/early-right" nonce="good"></script>"#,
            ),
            (
                "/inherits",
                POLICY,
                r#"<iframe srcdoc="<script src='/early-slower'></script>
                <script src='/early-wrong'></script>
                <link rel='stylesheet' href='/early-wrong-style'>"></iframe>"#,
            ),
            (
                "/policy-first",
                "Content-Type: text/html",
                r#"<meta http-equiv="Content-Security-Policy" content="script-src OWN/early-slower">
                <script src="/early-slower"></script>
                <script src="/early-wrong"></script>
                <link rel="stylesheet" href="/early-right-style">"#,
            ),
            (
                "/policy-later",
                "Content-Type: text/html",
                r#"<script src="/early-slower"></script>
                <script src="/early-right"></script>
                <meta http-equiv="content-security-policy" content="script-src 'none'">
                <script src="/early-wrong"></script>"#,
            ),
            (
                "/base-first",
                "Content-Type: text/html",
                r#"<base href="NEAR/deep/"><script src="OWN/early-slower"></script>
                <script src="early-right"></script>"#,
            ),
            (
                "/base-later",
                "Content-Type: text/html",
                r#"<script src="/early-slower"></script><script src="early-right"></script>
                <base href="NEAR/deep/"><script src="early-wrong"></script>"#,
            ),
            (
                "/referrer-first",
                "Content-Type: text/html",
                r#"<meta name="referrer" content="no-referrer">
                <script src="/early-slower?referrer-first"></script>
                <script src="/early-silent"></script>
                <script src="/early-open" referrerpolicy="unsafe-url"></script>
                <link rel="stylesheet" href="/early-silent-style">"#,
            ),
            (
                "/referrer-later",
                "Content-Type: text/html",
                r#"<script src="/early-slower"></script>
                <script src="/early-right"></script>
                <script src="/early-hidden" referrerpolicy="no-referrer"></script>
                <meta name="referrer" content="no-referrer">
                <script src="/early-wrong"></script>"#,
            ),
            (
                "/skips",
                "Content-Type: text/html",
                r#"<script src="/early-slower"></script>
                <template><script src="/early-wrong-1"></script><template></template>
                <link rel="stylesheet" href="/early-wrong-2"></template>
                <textarea><script src="/early-wrong-3"></script></textarea>
                <noscript><link rel="stylesheet" href="/early-wrong-4"></noscript>
                <!-- <script src="/early-wrong-5"></script> -->
                <title><script src="/early-wrong-6"></script></title>
                <style><script src="/early-wrong-7"></script></style>
                <script>"<script src='/early-wrong-8'>"</script>
                <script type="module" src="/early-wrong-9"></script>
                <script type="text/template" src="/early-wrong-10"></script>
                <script nomodule src="/early-wrong-11"></script>
                <script src="data:text/javascript,1"></script>
                <img src="/early-wrong-12"><link rel="icon" href="/early-wrong-13">
                <link rel="alternate stylesheet" title="other" href="/early-wrong-14">
                <script src="/early-right"></script>"#,
            ),
            (
                "/drawing",
                "Content-Type: text/html",
                r#"<script src="/early-slower"></script><script src="/early-right"></script>
                <svg><script src="/early-wrong-1"></script><style><a title="</style></svg>
                <script src='/early-wrong-2'></script>"></a></style></svg>"#,
            ),
            (
                "/writes-policy",
                "Content-Type: text/html",
                r#"<script>document.write(`<script src="/early-slower"><\/script>
                <meta http-equiv="Content-Security-Policy" content="script-src 'none'">`)</script>
                <script src="/early-wrong"></script>"#,
            ),
            (
                "/writes-comment",
                "Content-Type: text/html",
                r#"<script>document.write(`<script src="/early-slower"><\/script>
                <script src="/early-right"><\/script><!--`)</script>
                <script src="/early-wrong"></script>-->"#,
            ),
        ],
    );
    let expected = [
        "deep/early-right from ",
        "early-hidden from nowhere",
        "early-open from referrer-first",
        "early-right from base-later",
        "early-right from drawing",
        "early-right from nonces",
        "early-right from policy",
        "early-right from policy-later",
        "early-right from referrer-later",
        "early-right from skips",
        "early-right from writes-comment",
        "early-right-style from nonces",
        "early-right-style from policy-first",
        "early-silent from nowhere",
        "early-silent-style from nowhere",
        "early-slower from base-first",
        "early-slower from base-later",
        "early-slower from drawing",
        "early-slower from inherits",
        "early-slower from nonces",
        "early-slower from policy",
        "early-slower from policy-first",
        "early-slower from policy-later",
        "early-slower from referrer-later",
        "early-slower from skips",
        "early-slower from writes-comment",
        "early-slower from writes-policy",
        "early-slower?referrer-first from nowhere",
    ];
    assert_eq!(said, expected);
}

#[test]
#[ignore = "opens a browser window"]
fn a_style_sheet_loads_with_the_nonce_of_the_policy() {
    let said = visit(
        "style-nonce",
        &[
            (
                "/",
                "Content-Type: text/html\r\nContent-Security-Policy: \
                 style-src 'nonce-good'; script-src-elem 'nonce-good'",
                r#"<script nonce="good">SAY</script>
                <link rel="stylesheet" href="/style?1" nonce="good"
                    onload="say('right')" onerror="say('right-fails')">
                <link rel="stylesheet" href="/style?2" nonce="bad"
                    onload="say('wrong')" onerror="say('wrong-fails')">
                <link rel="stylesheet" href="/style?3"
                    onload="say('none')" onerror="say('none-fails')">
                <link rel="stylesheet" href="/style?4" nonce="good" nonce="good"
                    onload="say('twice')" onerror="say('twice-fails')">
                <link rel="preload" as="style" href="/style?5" nonce="good"
                    onload="say('preload')" onerror="say('preload-fails')">
                <link rel="preload" as="style" href="/style?6" nonce="good" nonce="good"
                    onload="say('preload-twice')" onerror="say('preload-twice-fails')">
                <link rel="preload" as="script" href="/script?1" nonce="good"
                    onload="say('preload-script')" onerror="say('preload-script-fails')">
                <link rel="preload" as="script" href="/script?2" nonce="good" nonce="good"
                    onload="say('preload-script-twice')" onerror="say('preload-script-twice-fails')">
                <link rel="modulepreload" href="/script?3" nonce="good" nonce="good"
                    onload="say('module-twice')" onerror="say('module-twice-fails')">
                <script nonce="good">
                const link = document.createElement("link");
                Object.assign(link, { rel: "stylesheet", href: "/style?7", nonce: "good" });
                link.onload = () => say("made");
                link.onerror = () => say("made-fails");
                document.head.append(link);
                onload = async () => {
                    // The page can't read the nonce there, but the element still has it.
                    const first = document.querySelector("link");
                    say(`attribute-${first.getAttribute("nonce")}`);
                    await new Promise((done) => {
                        first.onload = () => done(say("again"));
                        first.onerror = () => done(say("again-fails"));
                        first.href = "/style?8";
                    });
                    say("end");
                };
                </script>"#,
            ),
            ("/style", "Content-Type: text/css", "p { color: red }"),
            ("/script", "Content-Type: text/javascript", ""),
        ],
    );
    let expected = [
        "again",
        "attribute-",
        "made",
        "module-twice-fails",
        "none-fails",
        "preload",
        "preload-script",
        "preload-script-twice-fails",
        "preload-twice-fails",
        "right",
        "twice-fails",
        "wrong-fails",
    ];
    assert_eq!(said, expected);
}

/// A frame may know whether it can be seen, but not how large the page around it is or where in it the
/// frame lies.
#[test]
#[ignore = "opens a browser window"]
fn a_frame_only_learns_whether_it_can_be_seen() {
    let said = visit(
        "observer",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<style>
                div { height: 50px; overflow: scroll; } p { height: 60px; }
                .below { position: absolute; top: 5000px; }
                </style>
                <div><p></p><iframe src="/frame?own-scrolled"></iframe></div>
                <div><p></p><iframe src="NEAR/frame?near-scrolled"></iframe></div>
                <iframe src="NEAR/frame?near-shown"></iframe>
                <iframe class="below" src="/frame?own-below"></iframe>
                <iframe class="below" src="NEAR/frame?near-below"></iframe>
                <iframe class="below" src="FAR/frame?far-below"></iframe>
                <iframe src="FAR/frame?far-shown"></iframe>
                <script>SAY
                let left = 7;
                onmessage = () => --left || say("end");
                </script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<body>text<script>SAY
                let last;
                const margins = { rootMargin: "9000px", scrollMargin: "9000px" };
                document.body.append(document.createElement("hr"));
                const under = document.querySelector("hr");
                under.style = "position: absolute; top: 3000px";
                let sees_under;
                new IntersectionObserver(entries => sees_under = entries.at(-1).isIntersecting)
                    .observe(under);
                new IntersectionObserver(entries => last = entries.at(-1), margins)
                    .observe(document.body);
                wait(3000).then(async () => {
                    const { rootBounds, isIntersecting } = last;
                    const name = location.search.slice(1);
                    await say(`${name}-${rootBounds && "size"}-${isIntersecting}-${sees_under}`);
                    parent.postMessage("", "*");
                });
                </script>"#,
            ),
        ],
    );
    let expected = [
        // The browser doesn't tell another process where its frame is, so it only knows its own view.
        "far-below-null-true-false",
        "far-shown-null-true-false",
        "near-below-null-false-false",
        "near-scrolled-null-false-false",
        "near-shown-null-true-false",
        "own-below-size-true-false",
        "own-scrolled-size-true-false",
    ];
    assert_eq!(said, expected);
}

/// A page with many lazy pictures checks all of them for each frame.
#[test]
#[ignore = "opens a browser window"]
fn elements_outside_of_the_view_are_quick_to_check() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><style>
        body { margin: 0 } .box { position: relative } .at { position: absolute; width: 9px; height: 9px }
        #root, #scrolled { position: absolute; top: 20px; width: 100px; height: 100px; overflow: scroll }
        #up, #down, #small { position: absolute; top: 0; left: 200px; width: 50px }
        #up { transform: translateY(-5000px) } #down { transform: translateY(5000px) }
        #small { transform: scale(0.01); transform-origin: 0 0 }
        #sticky { position: sticky; top: 0; height: 9px }
        </style><body><div id="root"></div><div id="scrolled"><div id="sticky"></div></div><div id="up"></div><div id="down"></div>
        <div id="small"></div><div id="flat"></div><div id="deep"></div><script>SAY
        const put = (parent, top) => {
            const element = parent.appendChild(document.createElement("div"));
            element.className = "at";
            element.style.top = top;
            return element;
        };
        const sees = (target, options) => new Promise(done => {
            new IntersectionObserver(([it]) => {
                const [told, asked] = [it.boundingClientRect, target.getBoundingClientRect()];
                const same = JSON.stringify(told) === JSON.stringify(asked);
                done(same ? it.isIntersecting : "moved");
            }, options).observe(target);
        });
        // The time between the callbacks of a frame and the next task, the quickest of ten.
        const frame = async () => {
            const times = [];
            for (let i = 0; i < 10; i++) await new Promise(done => requestAnimationFrame(() => {
                const start = performance.now(), { port1, port2 } = new MessageChannel();
                port1.onmessage = () => done(times.push(performance.now() - start));
                port2.postMessage("");
            }));
            return Math.min(...times);
        };
        const check = async parent => {
            const observer = new IntersectionObserver(() => {});
            for (let i = 0; i < 500; i++) observer.observe(put(parent, "3000px"));
            await frame();
            const time = await frame();
            observer.disconnect();
            return time;
        };
        onload = async () => {
            const edge = [["100vh"], ["calc(100vh + 1px)"], ["calc(100vh + 1px)", { rootMargin: "2px" }]];
            const seen = edge.map(([top, options]) => sees(put(document.body, top), options));
            for (const top of ["50px", "300px"]) seen.push(sees(put(root, top), { root }));
            await say((await Promise.all(seen)).join("-"));
            const inside = [put(up, "5050px"), put(down, "50px"), put(small, "5000px"), sticky];
            inside.push(put(scrolled, "3000px"), put(scrolled, "50px"));
            scrolled.scrollTop = 2950;
            await say((await Promise.all(inside.map(target => sees(target)))).join("-"));
            let inner = deep;
            for (let i = 0; i < 100; i++) {
                inner = inner.appendChild(document.createElement("div"));
                inner.className = "box";
            }
            const [few, many] = [await check(flat), await check(inner)];
            await say(many < 5 * few ? "quick" : `${few} and ${many} ms`);
            say("end");
        };
        </script>"#,
    )];
    assert_eq!(
        say_in_order("outside-of-view", pages),
        [
            "true-false-true-true-false",
            "true-false-true-true-true-false",
            "quick"
        ]
    );
}

/// <https://webidl.spec.whatwg.org/#interface-prototype-object>
#[test]
#[ignore = "opens a browser window"]
fn the_prototypes_of_a_global_object_stay() {
    const TRY: &str = r#"
        const change = (name) => {
            for (let object = self; object; object = Object.getPrototypeOf(object)) {
                const other = Object.create(Object.getPrototypeOf(object));
                if (Reflect.setPrototypeOf(object, other)) return `${name}-changed`;
            }
            return `${name}-stays`;
        };"#;
    let page = r#"<script>SAY TRY
        const hear = (port) => new Promise((done) => (port.onmessage = ({ data }) => done(say(data))));
        onload = async () => {
            say(change("page"));
            await hear(new Worker("/worker.js?worker"));
            await hear(new SharedWorker("/worker.js?shared").port);
            say("end");
        };</script>"#;
    let worker = "TRY const said = change(location.search.slice(1));
        if (self.postMessage) postMessage(said);
        onconnect = ({ ports: [port] }) => port.postMessage(said);";
    let filled = |text: &str| &*text.replace("TRY", TRY).leak();
    let pages = [
        ("/", "Content-Type: text/html", filled(page)),
        (
            "/worker.js",
            "Content-Type: text/javascript",
            filled(worker),
        ),
    ];
    assert_eq!(
        say_in_order("prototypes", pages.to_vec().leak()),
        ["page-stays", "worker-stays", "shared-stays"]
    );
}

/// The page is busy while the frame sends more than can wait.
#[test]
#[ignore = "opens a browser window"]
fn a_flood_does_not_delete_the_messages_of_others() {
    let said = say_in_order(
        "flood",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="FAR/frame"></iframe><script>SAY
                const { port1, port2 } = new MessageChannel();
                // The browser keeps what is sent to the port until this has ended.
                onmessage = ({ ports: [port] }) => {
                    if (!port) return;
                    port.onmessage = ({ data }) => say(data);
                    frames[0].postMessage("", "*", [port1]);
                    let heard = "";
                    while (heard !== "flooded") {
                        const request = new XMLHttpRequest();
                        request.open("GET", "/heard", false);
                        request.send();
                        heard = request.responseText;
                    }
                    setTimeout(() => say("end"), 3000);
                };
                onload = () => {
                    port1.postMessage("kept");
                    postMessage("", "*", [port2]);
                };</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<script>SAY
                onmessage = ({ ports: [port] }) => {
                    port.postMessage("lost");
                    for (let i = 0; i < 2; i++) {
                        const own = new MessageChannel();
                        parent.postMessage("", "http://nobody.example", [own.port2]);
                        for (let i = 0; i < 2; i++) own.port1.postMessage(new Uint8Array(30 << 20));
                    }
                    // The browser has read all of that when it answers this.
                    setTimeout(() => {
                        history.length;
                        say("flooded");
                    });
                };</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["flooded", "kept"]);
}

/// Only the pages that need a new process then don't load.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_browser_goes_on_after_it_had_no_files_left() {
    let limit_files = |browser: &Browser, limit| {
        let mut limits = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let id = browser.0.id() as libc::pid_t;
        // SAFETY: the pointers are to a local variable.
        unsafe {
            let old = &mut limits;
            assert_eq!(
                libc::prlimit(id, libc::RLIMIT_NOFILE, std::ptr::null(), old),
                0
            );
            let old = std::mem::replace(&mut limits.rlim_cur, limit);
            let new = &limits;
            assert_eq!(
                libc::prlimit(id, libc::RLIMIT_NOFILE, new, std::ptr::null_mut()),
                0
            );
            old
        }
    };
    let (_, has_opened) = say_and_look(
        "no-files",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<body>text<script>SAY
            const open = async (src, time) => {
                const frame = document.createElement("iframe");
                frame.src = src;
                document.body.append(frame);
                await wait(time);
            };
            onload = async () => {
                // Afterwards a new frame needs no other files in the browser than its process.
                await open("/frame", 1000);
                await say("end");
                await wait(1000);
                for (;;) await open("FAR/frame", 200);
            };</script>"#,
        )],
        |browser| {
            let before = page_processes(browser).len();
            let limit = limit_files(browser, 3);
            std::thread::sleep(Duration::from_secs(5));
            assert_eq!(page_processes(browser).len(), before);
            // Each channel of a new process can be the one that gets no file.
            for room in 0..60 {
                let files = std::fs::read_dir(format!("/proc/{}/fd", browser.0.id())).unwrap();
                limit_files(browser, files.count() as u64 + room);
                std::thread::sleep(Duration::from_millis(250));
            }
            limit_files(browser, limit);
            let start = Instant::now();
            while page_processes(browser).len() == before
                && start.elapsed() < Duration::from_secs(20)
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            page_processes(browser).len() > before
        },
    );
    assert!(has_opened, "no page of another site opens any more");
}

/// How many rows of pixels the browser's own bar takes.
#[cfg(target_os = "linux")]
const BAR: i16 = 84;

/// Moves its caret from the start of the text to its third word and back, each half second.
const PAGE_WITH_A_CARET: &str = r#"<!DOCTYPE html>
<style>body { margin: 0 } input { font: 40px monospace; caret-color: #f00; width: 500px }</style>
<input value=". . . . . .">
<script>
const input = document.querySelector("input");
input.focus();
let end = 0;
setInterval(() => input.setSelectionRange(end = 4 - end, end), 500);
</script>"#;

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn all_pages_keep_the_pace_of_the_display() {
    let said = say_in_order(
        "pace",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><iframe src="FAR/field"></iframe><script>SAY
            let close = 0;
            let last = 0;
            requestAnimationFrame(function step() {
                const now = performance.now();
                close += now - last < 5;
                last = now;
                requestAnimationFrame(step);
            });
            wait(2000).then(async () => {
                close = 0;
                await wait(8000);
                // The caret moves 20 times meanwhile.
                say(close < 8 ? "even" : `uneven-${close}`);
                say("end");
            });</script>"#,
            ),
            (
                "/field",
                "Content-Type: text/html",
                r#"<input value="Some words"><script>
            const input = document.querySelector("input");
            input.focus();
            let end = 0;
            setInterval(() => input.setSelectionRange(end = 9 - end, end), 400);
            </script>"#,
            ),
        ],
    );
    assert_eq!(said, ["even"]);
}

/// The page shows about 4 GB of pictures, one after the other. The six in the row at the top stay.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn pictures_go_when_nothing_shows_them() {
    let (said, (megabytes, row)) = say_and_look(
        "pictures",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>
            body { margin: 0; background: white }
            #row > * { position: absolute; top: 0; width: 50px; height: 50px }
            #others { margin-top: 60px; height: 9px; overflow: hidden }
            </style><div id="row"></div><div id="others">
            <img id="image"><img id="vector"><div id="place" style="height: 9px"></div>
            <svg id="inline" width="1400" height="1400" fill="currentColor">
                <rect width="9" height="9" /></svg>
            </div><script>SAY
            // 4000 by 500 dots of one bit each, all in the first of two colors.
            const header = [0x4d42, 250062, 0, 0, 0, 62, 0, 40, 0, 4000, 0, 500, 0, 1, 1];
            const picture = red => {
                const data = new Uint8Array(250062);
                new Uint16Array(data.buffer).set(header);
                data[56] = red;
                return URL.createObjectURL(new Blob([data], { type: "image/bmp" }));
            };
            const drawing = "data:image/svg+xml," + encodeURIComponent(
                `<svg xmlns="http://www.w3.org/2000/svg" width="1400" height="1400">
                <rect width="1400" height="1400" fill="red" /></svg>`);
            vector.src = drawing;

            const later = new Image();
            later.src = picture(255);
            row.innerHTML = `<img src="${picture(255)}"><video poster="${picture(255)}"></video>
                <div style="background: url(${picture(255)})"></div><img src="${drawing}">
                <div style="background: url(${drawing}) 0 0 / 1300px 1300px"></div>`;
            const line_up = () => [...row.children].forEach((box, i) => box.style.left = i * 60 + "px");
            line_up();

            const ways = [
                () => image.src = picture(0),
                () => place.innerHTML = `<img src=${picture(0)}>`,
                () => place.innerHTML = `<video poster=${picture(0)}></video>`,
                () => place.style.background = `url(${picture(0)})`,
                i => vector.width = 1400 + i,
                i => place.style.background = `url(${drawing}) 0 0 / ${1400 + i}px 1400px`,
                i => inline.setAttribute("width", 1400 + i),
                i => inline.style.color = `rgb(${i}, 0, 0)`,
            ];
            (async () => {
                await wait(1000);
                for (const way of ways) {
                    for (let i = 0; i < 80; i++) {
                        way(i);
                        await wait(50);
                    }
                }
                row.append(later);
                line_up();
                await wait(1000);
                say("end");
            })();
            </script>"#,
        )],
        |browser| {
            let id = browser.0.id();
            let status = std::fs::read_to_string(format!("/proc/{id}/status")).unwrap();
            let most = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
            let kilobytes = most.unwrap().trim().trim_end_matches(" kB");
            let (display, root) = browser.1.connect();
            let window = window_of(&display, root, id).unwrap();
            let row = display.get_image(ImageFormat::Z_PIXMAP, window, 0, BAR + 25, 360, 1, !0);
            let row = row.unwrap().reply().unwrap().data;
            let colors: Vec<_> = (0..6)
                .map(|i| <[u8; 3]>::try_from(&row[(i * 60 + 25) * 4..][..3]).unwrap())
                .collect();
            (kilobytes.parse::<usize>().unwrap() / 1024, colors)
        },
    );
    assert_eq!(said, [""; 0]);
    assert_eq!(row, [[0, 0, 255]; 6]);
    assert!(megabytes < 1000, "{megabytes} MB");
}

/// Each drawing is green where the test looks. The last ones only have a size from the style sheet,
/// and would be far too large without it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn inline_drawings_have_the_styles_of_the_page() {
    let (_, colors) = say_and_look(
        "drawings",
        &[(
            "/",
            "Content-Type: text/html",
            r##"<!DOCTYPE html><style>
            body { margin: 0; background: white }
            #row > * { position: absolute; top: 0 }
            #row svg { display: block; width: 50px; height: 50px }
            .green { color: lime }
            .red { color: red }
            .deep path { fill: lime }
            .part { fill: red }
            .part.changed { fill: lime }
            .own { fill: red }
            a:link { color: lime }
            a:visited { color: red }
            #row .large { width: 100px; height: 100px }
            </style>
            <svg style="position: absolute; width: 0; height: 0"><symbol id="part" viewBox="0 0 20 20">
                <path fill="red" d="M0 0h20v20H0z" /><path fill="lime" d="M10 10h10v10H10z" />
            </symbol></svg>
            <div id="row">
            <svg viewBox="0 0 9 9" class="green"><path fill="currentColor" d="M0 0h9v9H0z" /></svg>
            <div class="green"><svg viewBox="0 0 9 9" fill="currentColor"><path d="M0 0h9v9H0z" /></svg></div>
            <div class="green"><svg viewBox="0 0 9 9" style="fill: currentcolor"><path d="M0 0h9v9H0z" /></svg></div>
            <svg viewBox="0 0 9 9" class="deep"><g><path d="M0 0h9v9H0z" /></g></svg>
            <svg viewBox="0 0 9 9" class="own"><style>.in { fill: lime }</style><path class="in" d="M0 0h9v9H0z" /></svg>
            <a href="/"><svg viewBox="0 0 9 9" fill="currentColor"><path d="M0 0h9v9H0z" /></svg></a>
            <div class="red" id="around"><svg viewBox="0 0 9 9" fill="currentColor"><path d="M0 0h9v9H0z" /></svg></div>
            <svg viewBox="0 0 9 9"><g><path class="part" d="M0 0h9v9H0z" /></g></svg>
            <svg><use href="#part" /></svg>
            <svg class="large"><use href="#part" /></svg>
            </div><script>SAY
            [...row.children].forEach((box, i) => box.style.left = i * 60 + "px");
            (async () => {
                await wait(1500);
                around.className = "green";
                await wait(1500);
                document.querySelector(".part").classList.add("changed");
                document.querySelector(".large").classList.remove("large");
                await wait(1500);
                say("end");
            })();
            </script>"##,
        )],
        |browser| {
            let (display, root) = browser.1.connect();
            let window = window_of(&display, root, browser.0.id()).unwrap();
            let row = display.get_image(ImageFormat::Z_PIXMAP, window, 0, BAR + 38, 600, 1, !0);
            let row = row.unwrap().reply().unwrap().data;
            (0..10)
                .map(|i| <[u8; 3]>::try_from(&row[(i * 60 + 38) * 4..][..3]).unwrap())
                .collect::<Vec<_>>()
        },
    );
    assert_eq!(colors, [[0, 255, 0]; 10]);
}

/// The first six are green where the test looks, and the last two are black at half opacity. The
/// wide one is drawn 320 pixels wide in the middle of 500.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn inline_drawings_fit_their_boxes_and_follow_changes() {
    let (_, [small, wide]) = say_and_look(
        "drawings-fit",
        &[(
            "/",
            "Content-Type: text/html; charset=utf-8",
            r##"<!DOCTYPE html><style>
            body { margin: 0; background: white }
            #row > * { position: absolute; top: 0 }
            #row svg { display: block; width: 50px; height: 50px }
            #row .small svg { width: 20px; height: 20px }
            #twin { position: absolute; top: 200px; width: 50px }
            #wide { position: absolute; top: 100px; width: 500px }
            </style>
            <div id="row">
            <svg viewBox="0 0 9 9"><path fill="red" d="M0 0h9v9H0z" /><g><path id="deep" fill="lime" d="M0 0h1v1H0z" /></g></svg>
            <div class="small" id="grows"><svg viewBox="0 0 9 9"><path fill="lime" d="M0 0h9v9H0z" /></svg></div>
            <svg viewBox="0 0 20 10" preserveAspectRatio="xMidYMid slice"><path fill="red" d="M0 0h20v10H0z" /><path fill="lime" d="M11 0h3v10h-3z" /></svg>
            <svg viewBox="0 0 20 10" preserveAspectRatio="xMinYMid slice"><path fill="red" d="M0 0h20v10H0z" /><path fill="lime" d="M6 0h3v10H6z" /></svg>
            <svg viewBox="0 0 8 8" style="transform: scale(-1)"><path fill="red" d="M0 0h8v8H0z" /><path fill="lime" d="M0 0h4v4H0z" /></svg>
            <svg viewBox="0 0 9 9"><linearGradient id="größe"><stop stop-color="lime" /></linearGradient><path fill="url(#größe)" d="M0 0h9v9H0z" /></svg>
            <svg viewBox="0 0 9 9" style="opacity: 0.5"><path d="M0 0h9v9H0z" /></svg>
            <svg viewBox="0 0 9 9" opacity="0.5"><path d="M0 0h9v9H0z" /></svg>
            </div>
            <div id="twin"><svg viewBox="0 0 9 9"><path fill="lime" d="M0 0h9v9H0z" /></svg></div>
            <div id="wide"><svg width="100%" height="32" viewBox="0 0 100 10"><path fill="lime" d="M0 0h100v10H0z" /></svg></div>
            <script>SAY
            [...row.children].forEach((box, i) => box.style.left = i * 60 + "px");
            (async () => {
                await wait(1500);
                deep.setAttribute("d", "M0 0h9v9H0z");
                twin.remove();
                grows.className = "";
                await wait(1500);
                say("end");
            })();
            </script>"##,
        )],
        |browser| {
            let (display, root) = browser.1.connect();
            let window = window_of(&display, root, browser.0.id()).unwrap();
            [38, 105].map(|y| {
                let row = display.get_image(ImageFormat::Z_PIXMAP, window, 0, BAR + y, 600, 1, !0);
                let row = row.unwrap().reply().unwrap().data;
                move |x: usize| <[u8; 3]>::try_from(&row[x * 4..][..3]).unwrap()
            })
        },
    );
    const GREEN: [u8; 3] = [0, 255, 0];
    let small: Vec<_> = (0..8).map(|i| small(i * 60 + 38)).collect();
    assert_eq!(small[..6], [GREEN; 6]);
    for half in small[6..].iter().flatten() {
        assert!(half.abs_diff(128) < 4, "{small:?}");
    }
    assert_eq!(
        [60, 120, 380, 440].map(wide),
        [[255; 3], GREEN, GREEN, [255; 3]]
    );
}

/// The left half of the picture is black, and the rest is transparent.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn masks_hide_parts_of_a_box() {
    const WHITE: [u8; 3] = [255; 3];
    let page = r#"<style>
        * { margin: 0 }
        body { overflow: hidden }
        #row > * { position: absolute; top: 0; width: 50px; height: 50px; box-sizing: border-box }
        i, #before::before { display: block; width: 50px; height: 50px; background: lime }
        #before::before { content: ""; mask: url(/half) no-repeat }
        </style><body><div id="row">
        <i style="mask: url(/half) no-repeat"></i>
        <i style="-webkit-mask: url(/half) center / 100% 100%"></i>
        <i style="mask: url(/half) no-repeat content-box; padding-left: 25px"></i>
        <div style="transform-style: preserve-3d"><div>
            <i style="mask: url(/half) no-repeat"></i></div></div>
        <i id="drawn"></i>
        <i style="mask-image: linear-gradient(black, transparent)"></i>
        <i style="mask: url(FAR/allowed) no-repeat"></i>
        <i style="background: url(FAR/half)"></i>
        <i id="far"></i>
        <i style="mask: url(/half) 0 0 / 16px 50px"></i>
        <i style="mask: url(/light) no-repeat; mask-mode: luminance"></i>
        <i style="mask: url(/half) no-repeat; font: 9px serif">text</i>
        <b id="before"></b>
        <i id="changes" style="mask: url(/half) no-repeat; background: red"></i>
        <i style="mask: url(/long) 0 0 / cover; height: 1000px"></i>
        <i style="background: url(/long) 0 0 / cover black; height: 1000px"></i>
        <i style="mask: url(/half) no-repeat; width: 1100px"></i>
        </div><script>SAY
        [...row.children].forEach((box, i) => {
            box.style.left = i % 9 * 60 + "px";
            box.style.top = i > 8 ? "60px" : "0";
        });
        onload = () => {
            // The picture is there already, but only as a background.
            far.style.mask = "url(FAR/half) no-repeat";
            changes.style.background = "lime";
            const canvas = document.createElement("canvas");
            canvas.width = canvas.height = 50;
            canvas.getContext("2d").fillRect(0, 0, 25, 50);
            drawn.style.maskImage = `url(${canvas.toDataURL()})`;
            say(CSS.supports("mask-image", "url(a)"));
            say("end");
        };</script>"#;
    let half = r#"<svg xmlns="http://www.w3.org/2000/svg" width="50" height="50">
        <path d="M0 0h25v50H0z"/></svg>"#;
    let light = r#"<svg xmlns="http://www.w3.org/2000/svg" width="50" height="50">
        <path d="M0 0h50v50H0z"/><path d="M0 0h25v50H0z" fill="white"/></svg>"#;
    // At a height of 1000 pixels, its width is larger than an i32.
    let long = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10000000" height="1">
        <path d="M0 0h10000000v1H0z"/></svg>"#;
    let svg = "Content-Type: image/svg+xml";
    let allowed = "Content-Type: image/svg+xml\r\nAccess-Control-Allow-Origin: *";
    let pages = vec![
        ("/", "Content-Type: text/html", page),
        ("/half", svg, half),
        ("/light", svg, light),
        ("/long", svg, long),
        ("/allowed", allowed, half),
    ];
    let expected = [
        [LIME, WHITE],
        [LIME, WHITE],
        [WHITE, LIME],
        [LIME, WHITE],
        [LIME, WHITE],
        [LIME, LIME],
        [LIME, WHITE],
        [[0; 3], WHITE],
        [WHITE, WHITE],
        [WHITE, LIME],
        [LIME, WHITE],
        [LIME, LIME],
        [LIME, WHITE],
        [LIME, WHITE],
        [LIME, LIME],
        [[0; 3], [0; 3]],
        [LIME, LIME],
    ];
    let places: Vec<_> = (0..expected.len())
        .flat_map(|i| [12, 37].map(|x| (i % 9 * 60 + x, i / 9 * 60 + 25)))
        .collect();
    let (said, colors) = say_and_look("masks", pages.leak(), |browser| {
        colors_at(browser, &places, expected.as_flattened())
    });
    assert_eq!(said, ["true"]);
    assert_eq!(colors, expected.as_flattened());
}

/// Returns the colors at these places of the page, once they are as expected or after a while.
#[cfg(target_os = "linux")]
fn colors_at(browser: &Browser, places: &[(usize, usize)], expected: &[[u8; 3]]) -> Vec<[u8; 3]> {
    let (display, root) = browser.1.connect();
    let window = window_of(&display, root, browser.0.id()).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let area = display.get_image(ImageFormat::Z_PIXMAP, window, 0, BAR, 540, 120, !0);
        let area = area.unwrap().reply().unwrap().data;
        let color = |&(x, y): &(usize, usize)| area[(y * 540 + x) * 4..][..3].try_into().unwrap();
        let colors: Vec<[u8; 3]> = places.iter().map(color).collect();
        if colors == expected || Instant::now() > end {
            return colors;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "opens a browser window"]
fn frames_of_other_sites_only_move_once_they_are_shown() {
    const HTML: &str = "Content-Type: text/html";
    let said = say_in_order(
        "hidden-frames",
        &[
            (
                "/",
                HTML,
                r#"<body><div style="display: none"><iframe src="FAR/frame"></iframe>
                <iframe src="/frame"></iframe></div>
                <iframe src="FAR/frame"></iframe>
                <iframe src="FAR/frame" width="0" height="0" style="border: 0"></iframe>
                <script>SAY
                const frames = [...document.querySelectorAll("iframe")];
                const moved = async () => {
                    const counts = await Promise.all(frames.map(frame => new Promise(done => {
                        const { port1, port2 } = new MessageChannel();
                        port1.onmessage = event => done(event.data);
                        frame.contentWindow.postMessage("", "*", [port2]);
                    })));
                    return counts.map(([frames, distance]) => frames > 3 && distance > 0).join("-");
                };
                onload = async () => {
                    const hidden = await moved();
                    frames[0].parentNode.style.display = "block";
                    await new Promise(done => setTimeout(done, 1000));
                    say(hidden + "_" + await moved());
                    say("end");
                };</script>"#,
            ),
            (
                "/frame",
                HTML,
                r#"<style>@keyframes move { to { transform: translateX(100px) } }</style>
                <p style="animation: move 100s linear infinite">.<script>
                let count = 0;
                requestAnimationFrame(function step() { count++; requestAnimationFrame(step); });
                const distance = () =>
                    new DOMMatrix(getComputedStyle(document.querySelector("p")).transform).e;
                onmessage = ({ ports: [port] }) => {
                    const before = count, place = distance();
                    setTimeout(() => port.postMessage([count - before, distance() - place]), 1000);
                };</script>"#,
            ),
        ],
    );
    assert_eq!(said, ["false-true-true-true_true-true-true-true"]);
}

/// Text far from the window isn't drawn. Each column brings text into view in another way.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn text_is_drawn_wherever_it_comes_into_view() {
    const STYLE: &str = "<style>body { margin: 0; height: 40000px }
        i { position: absolute; width: 50px; height: 50px; font: 40px/50px sans-serif; color: lime;
            text-decoration: underline 50px; text-underline-offset: -40px; overflow: hidden }</style>";
    let page = format!(
        r#"{STYLE}<body>
        <i style="top: 20000px; left: 0">mm</i>
        <i style="position: fixed; top: 0; left: 60px">mm</i>
        <div style="position: absolute; left: 120px; height: 40000px">
            <i style="position: sticky; display: block; top: 0">mm</i></div>
        <i style="top: 0; left: 180px; overflow: visible; color: red; text-decoration-color: red;
            text-shadow: 0 20000px lime">m</i>
        <i style="top: 0; left: 240px; transform: translateY(20000px)">mm</i>
        <i id="moved" style="top: 0; left: 300px">mm</i>
        <div style="position: absolute; top: 30000px; left: 360px">
            <i style="top: -10000px; left: 0">mm</i></div>
        <iframe src="/frame" style="position: absolute; border: 0; top: 12000px; left: 420px;
            width: 50px; height: 50px"></iframe>
        <div style="position: absolute; top: 20000px; left: 480px; width: 50px; height: 50px;
            overflow: hidden"><div id="inner" style="height: 9000px">
            <i style="position: relative; display: block; top: 8000px">mm</i></div></div>
        <script>SAY
        onload = () => setTimeout(() => {{
            scrollTo(0, 20000);
            setTimeout(() => {{
                moved.style.top = "20000px";
                document.querySelector("iframe").style.height = "9000px";
                inner.parentNode.scrollTop = 8000;
                say(scrollY);
                say("end");
            }}, 500);
        }}, 500);</script>"#
    );
    let frame = format!(r#"{STYLE}<body><i style="top: 8000px; left: 0">mm</i>"#);
    let html = "Content-Type: text/html";
    let pages = vec![("/", html, &*page.leak()), ("/frame", html, &*frame.leak())];
    let places: Vec<_> = (0..9).map(|i| (i * 60 + 25, 25)).collect();
    let (said, colors) = say_and_look("far-text", pages.leak(), |browser| {
        colors_at(browser, &places, &[LIME; 9])
    });
    assert_eq!(said, ["20000"]);
    assert_eq!(colors, [LIME; 9]);
}

/// Each color needs a picture of 4 MB, and a page process may have four of them.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn masks_of_earlier_colors_go() {
    let megabytes = [1, 200].map(|changes| {
        let page = r#"<style>
            body { margin: 0; overflow: hidden }
            #box { width: 1000px; height: 1000px; background: red; mask: url(/hole) }
            </style><div id="box"></div><script>SAY
            onload = async () => {
                await wait(1000);
                for (let i = CHANGES; i--;) {
                    box.style.background = `rgb(0, ${255 - i}, 0)`;
                    await wait(50);
                }
                await wait(1000);
                say("end");
            };</script>"#;
        let page = page.replace("CHANGES", &changes.to_string()).leak();
        let hole = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1000" height="1000">
            <path d="M0 0h1000v1000H0zM100 0v1000h100V0z" fill-rule="evenodd"/></svg>"#;
        let pages = vec![
            ("/", "Content-Type: text/html", &*page),
            ("/hole", "Content-Type: image/svg+xml", hole),
        ];
        let expected = [LIME, [255; 3]];
        let name = format!("colors-{changes}");
        let (_, megabytes) = say_and_look(&name, pages.leak(), |browser| {
            let colors = colors_at(browser, &[(50, 50), (150, 50)], &expected);
            assert_eq!(colors, expected, "after {changes} changes");
            let status = std::fs::read_to_string(format!("/proc/{}/status", browser.0.id()));
            let status = status.unwrap();
            let memory = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
            let kilobytes = memory.unwrap().trim().trim_end_matches(" kB");
            kilobytes.parse::<usize>().unwrap() / 1024
        });
        megabytes
    });
    // The pictures of all colors would be 800 MB.
    assert!(megabytes[1] < megabytes[0] + 200, "{megabytes:?} MB");
}

/// The pictures of three boxes are 12 MB, so there's no room for those of another theme or page
/// as long as these are there.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn masks_come_back_after_a_change_of_all_colors() {
    let page = r#"<style>
        body { margin: 0; overflow: hidden }
        div { position: absolute; top: 0; width: 180px; height: 120px; overflow: hidden }
        i { display: block; width: 1000px; height: 1000px; mask: url(/hole) }
        </style><body>
        <div><i style="background: rgb(COLOR)"></i></div>
        <div style="left: 180px"><i style="background: rgb(COLOR)"></i></div>
        <div style="left: 360px"><i style="background: rgb(COLOR)"></i></div>
        <script>SAY</script>"#;
    let [mut first, mut second] = [page.to_owned(), page.to_owned()];
    for i in 0..3 {
        first = first.replacen("COLOR", &format!("{}, 0, 0", 255 - i), 1);
        second = second.replacen("COLOR", &format!("0, {}, 0", 155 - i), 1);
    }
    first += r#"<script>
        let shown = 0;
        onpageshow = async () => {
            await wait(1000);
            if (shown++) {
                return say("end");
            }
            document.querySelectorAll("i").forEach((box, i) => {
                box.style.background = `rgb(0, ${255 - i}, 0)`;
            });
            await wait(1000);
            if (PAGES === 1) {
                say("end");
            } else {
                location = "/second";
            }
        };</script>"#;
    second += r#"<script>
        onload = async () => {
            await wait(1000);
            if (PAGES === 2) {
                say("end");
            } else {
                history.back();
            }
        };</script>"#;
    let hole = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1000" height="1000">
        <path d="M0 0h1000v1000H0zM100 0v1000h100V0z" fill-rule="evenodd"/></svg>"#;
    let places: Vec<_> = [50, 150, 230, 330, 410, 510].map(|x| (x, 50)).into();
    // The first page with its other colors, the second page, and the first page once more.
    for (pages, green) in [(1, 255), (2, 155), (3, 255)] {
        let [first, second] =
            [&first, &second].map(|page| &*page.replace("PAGES", &pages.to_string()).leak());
        let expected: Vec<_> = (0..3).flat_map(|i| [[0, green - i, 0], [255; 3]]).collect();
        let served = vec![
            ("/", "Content-Type: text/html", first),
            ("/second", "Content-Type: text/html", second),
            ("/hole", "Content-Type: image/svg+xml", hole),
        ];
        let (_, colors) = say_and_look(&format!("theme-{pages}"), served.leak(), |browser| {
            colors_at(browser, &places, &expected)
        });
        assert_eq!(colors, expected, "after {pages} pages");
    }
}

/// Each of these boxes needs large textures of its own, and all sites share the memory for them.
/// So many aren't drawn, but a normal number is, also afterwards.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn effects_have_a_limit_for_memory() {
    // The A of this font is 2,000 times as wide as its size says.
    const FONT: &str = "\
        AAEAAAAKAIAAAwAgT1MvMkFIP6UAAAEoAAAAYGNtYXAADACUAAABkAAAADRnbHlmTy4RTgAAAcwAAAA0aGVhZC3L\
        0loAAACsAAAANmhoZWF9EYMiAAAA5AAAACRobXR4ABAAAAAAAYgAAAAGbG9jYQAaAAwAAAHEAAAABm1heHAABAAG\
        AAABCAAAACBuYW1lyMHGdgAAAgAAAABOcG9zdAAoAAAAAAJQAAAAJgABAAAAAQAAnKnBm18PPPUAAQAQAAAAAOdb\
        SqkAAAAA51tKqcGAwYA+gD6AAAAAAwACAAAAAAAAAAEAAAAQAAAAAAAQAACDEH0AAAEAAAAAAAAAAAAAAAAAAAAB\
        AAEAAAACAAQAAQAAAAAAAgAAAAAAAAAAAAAAAAAAAAAAAwAQAZAABQAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\
        AAAAAAAAAAAAAAABAAAAAAAAAAAAAAAAPz8/PwAAAEEAQQAQAAAAAAAQAAAAAAAAAAAAAAAAAAAAAAAgAAAAEAAA\
        AAAAAAAAAAIAAAADAAAAFAADAAEAAAAUAAQAIAAAAAQABAABAAAAQf//AAAAQf///8AAAQAAAAAAAAAMABoAAAAB\
        /////wABAAEAAwAABzUzFQECAQICAAABwYDBgD6APoAAAwAAAREhEcGAfQDBgH0AgwAAAAAEADYAAQAAAAAAAQAB\
        AAAAAQAAAAAAAgAHAAEAAwABBAkAAQACAAgAAwABBAkAAgAOAApHUmVndWxhcgBHAFIAZQBnAHUAbABhAHIAAAAC\
        AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIAAAAkAAA=";
    let page = r#"<style>
        @font-face { font-family: G; src: url(data:font/ttf;base64,FONT) }
        * { margin: 0 }
        div { position: fixed; inset: 0 }
        .normal { background: red; opacity: .5 }
        .many { white-space: nowrap; STYLE }
        #moves { background: #0f01; inset: 0 90% 90% 0 }
        </style><script>SAY
        const add = (kind, count) => {
            const boxes = [...Array(count)].map((_, i) => {
                const box = document.createElement("div");
                box.className = kind;
                box.style.setProperty("--i", i);
                box.style.setProperty("--c", `rgb(${i % 256} ${i >> 8} 0 / .1)`);
                if (kind === "many") box.textContent = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
                return box;
            });
            document.body.replaceChildren(...boxes);
        };
        onload = () => {
            add("many", 1000);
            // Everything is drawn again for each step.
            const moves = document.createElement("div");
            moves.id = "moves";
            document.body.append(moves);
            for (let i = 1; i < 30; i++) setTimeout(() => moves.style.left = i + "px", i * 100);
            setTimeout(() => add("normal", 20), 4000);
            setTimeout(() => say("end"), 5000);
        };</script><body>"#;
    for style in [
        "background: rgb(255 0 0 / .01); opacity: .9",
        "background: rgb(255 0 0 / .01); filter: blur(1px)",
        "background: linear-gradient(45deg, #f001, #0f01); clip-path: circle(calc(300px + var(--i) * .1px))",
        "border: 9px dashed var(--c); border-radius: 300px",
        "font-size: calc(250px + var(--i) * .07px)",
        "font: calc(1px + var(--i) * .007px) G",
        "font-size: 90px; text-decoration: underline wavy calc(1px + var(--i) * 1px) var(--c)",
    ] {
        let page: &str = page.replace("STYLE", style).replace("FONT", FONT).leak();
        let pages = vec![("/", "Content-Type: text/html", page)].leak();
        let (_, megabytes) = say_and_look("effects", pages, |browser| {
            wait_for_color(browser, RED);
            let status = std::fs::read_to_string(format!("/proc/{}/status", browser.0.id()));
            let status = status.unwrap();
            let most = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
            let kilobytes = most.unwrap().trim().trim_end_matches(" kB");
            kilobytes.parse::<usize>().unwrap() / 1024
        });
        println!("{style}: {megabytes} MB");
        assert!(megabytes < 1500, "{style}: {megabytes} MB");
    }
}

/// The first frame needs more than there's room for, so its last box is left out. The page around
/// it and the other frame keep their own parts. The letters differ, because one that is drawn for a
/// page is there for all.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_frame_leaves_room_for_other_pages() {
    const STYLE: &str = r#"
        body { margin: 0; overflow: hidden }
        div, iframe { position: absolute; border: 0; left: 0; top: 0; width: 100%; height: 500px }
        .effect { background: var(--c); opacity: .999 }
        .letter { color: var(--c); font-size: 400px; line-height: 500px; overflow: hidden }"#;
    let page = r#"<style>STYLE
        iframe { width: 450px }
        #other { left: 150px; width: 150px }
        #own { --c: red; left: 300px; width: 150px }
        </style><iframe src="NEAR/frame"></iframe><script>SAY
        onmessage = () => setTimeout(() => {
            document.body.insertAdjacentHTML("beforeend",
                `<iframe id="other" src="NEAR/other"></iframe><div id="own" class="OWN">M</div>`);
            say("end");
        }, 1000);</script>"#;
    let other = r#"<style>STYLE</style><div class="OWN" style="--c: lime">N</div>"#;
    let frame = r#"<style>STYLE
        .many { --c: #0f01; white-space: nowrap }
        .many.effect { opacity: .5 }
        .many.letter { font-size: calc(300px - var(--i) * .1px) }
        .many.gradient {
            background: linear-gradient(to right, var(--colors)); border-radius: 9px; transform: rotate(1deg)
        }
        .many.border {
            box-sizing: border-box; width: 6100px; height: 6100px; border: 2030px solid;
            border-image: linear-gradient(#0f01, #ff01) 33.3% fill
        }
        .many.blur {
            width: 4300px; height: 4300px; background: #0f01; filter: blur(2px);
            transform: perspective(500px) translateZ(-20000px) rotateY(5deg); transform-origin: 0 0
        }
        .many.blur:nth-child(3) { filter: none; opacity: .9 }
        </style><body><script>
        const wait = time => new Promise(done => setTimeout(done, time));
        onload = async () => {
            const colors = [...Array(600)].map((_, i) => `rgb(${i % 256} 99 0 / .1)`);
            document.body.style.setProperty("--colors", colors);
            let number = 0;
            for (let step = 0; step < STEPS; step++) {
                const boxes = [...Array(COUNT)].map(() => {
                    const box = document.createElement("div");
                    box.className = "many KIND";
                    box.style.setProperty("--i", number++ % 500);
                    box.textContent = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
                    return box;
                });
                document.body.prepend(...boxes);
                await wait(500);
            }
            document.body.insertAdjacentHTML(
                "beforeend", `<div class="OWN" style="--c: blue; width: 150px">H</div>`);
            parent.postMessage("", "*");
        };</script>"#;
    for (kind, own, steps, count) in [
        ("effect", "effect", "1", "2500"),
        ("letter", "letter", "1", "2500"),
        // The letters of earlier steps are there already.
        ("letter", "letter", "8", "15"),
        // Each color of these is a piece of its own.
        ("gradient", "effect", "1", "5"),
        // And these have nine large ones each.
        ("border", "effect", "1", "5"),
        // The first two and the third use up nearly all, and then the fourth doesn't fit.
        ("blur", "effect", "1", "4"),
    ] {
        let [page, frame, other] = [page, frame, other].map(|page| {
            let page = page.replace("STYLE", STYLE).replace("KIND", kind);
            let page = page.replace("OWN\"", &format!("{own}\""));
            &*page.replace("STEPS", steps).replace("COUNT", count).leak()
        });
        let html = "Content-Type: text/html";
        let pages = [("/", page), ("/frame", frame), ("/other", other)];
        let pages = pages.map(|(path, page)| (path, html, page)).to_vec().leak();
        say_and_look("shared-limit", pages, |browser| {
            let end = Instant::now() + Duration::from_secs(60);
            loop {
                let (display, root) = browser.1.connect();
                let window = window_of(&display, root, browser.0.id()).unwrap();
                let row = display.get_image(ImageFormat::Z_PIXMAP, window, 0, 300, 450, 1, !0);
                let row = row.unwrap().reply().unwrap().data;
                let shows = |x: usize, color: [u8; 3]| {
                    let mut pixels = row[x * 4..][..600].chunks(4);
                    pixels.any(|pixel| pixel[..3] == color)
                };
                // Blue, green and red.
                let shown = [(0, [255, 0, 0]), (150, [0, 255, 0]), (300, RED)]
                    .map(|(x, color)| shows(x, color));
                // Where large ones are left out, there can still be room for the small box.
                if shown[1..] == [true, true] && (!shown[0] || ["border", "blur"].contains(&kind)) {
                    break;
                }
                assert!(Instant::now() < end, "{count} {kind}: {shown:?}");
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    }
}

/// The page needs all that it can have, and each of its many frames has only a small part. That's
/// enough for a rounded box of any size, because only its corners need a texture.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn large_rounded_boxes_need_little_room() {
    const PAGE: &str = r#"<style>
        body { margin: 0 }
        div, #shown { position: absolute; left: 0; top: 0; width: 100%; height: 100%; border: 0 }
        div { background: #00f1; opacity: .5 }
        </style><script>SAY
        onload = async () => {
            document.body.innerHTML = "<div></div>".repeat(2500)
                + "<iframe></iframe>".repeat(200) + `<iframe id="shown" src="/box"></iframe>`;
            await new Promise(done => shown.onload = done);
            say("end");
        };</script>"#;
    const BOX: &str = r#"<style>body { margin: 0 }</style>
        <div style="height: 100vh; background: red; border-radius: 9px"></div>"#;
    const HTML: &str = "Content-Type: text/html";
    let pages = &[("/", HTML, PAGE), ("/box", HTML, BOX)];
    say_and_look("rounded-box", pages, |browser| wait_for_color(browser, RED));

    // Only a small part of these corners can be seen.
    const CIRCLE: &str = r#"<style>body { margin: 0; overflow: hidden }</style>
        <div style="position: absolute; left: -8000px; top: -10px; width: 20000px; height: 20000px;
            border-radius: 45%; background: linear-gradient(red, red)"></div>
        <p style="position: absolute; top: 400px">Text</p>
        <script>SAY onload = () => say("end");</script>"#;
    let pages = &[("/", HTML, CIRCLE)];
    say_and_look("circle", pages, |browser| wait_for_color(browser, RED));
}

/// Also for mistakes that come after the script has run. The page's own errors say everything.
#[test]
#[ignore = "opens a browser window"]
fn errors_in_scripts_of_other_sites_say_nothing_about_them() {
    const PAGE: &str = r#"<script>SAY
        onerror = (message, address, line, column, error) =>
            say(encodeURIComponent([message, address && "address", line && "line", !!error]));
        setTimeout(() => ownName);
        </script><script src="FAR/other"></script><script src="FAR/later"></script>
        <script>setTimeout(() => say("end"), 500)</script>"#;
    let pages = &[
        ("/", "Content-Type: text/html", PAGE),
        ("/other", "Content-Type: text/javascript", "otherName"),
        (
            "/later",
            "Content-Type: text/javascript",
            "setTimeout(() => laterName)",
        ),
    ];
    let said = visit("errors", pages);
    let hidden = "Script%20error.%2C%2C0%2Cfalse";
    let own = "ownName%20is%20not%20defined%2Caddress%2Cline%2Ctrue";
    assert_eq!(said, [hidden, hidden, own]);
}

/// The boxes at the bottom need more than the limit, so the one above isn't drawn. Later the page
/// only takes the first ones away. WebRender draws the page in tiles that are 512 pixels high, and
/// the box above is in another one, so the window has to be larger than that.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn what_was_left_out_comes_back() {
    const PAGE: &str = r#"<style>
        div { position: absolute; left: 0; width: 100% }
        #many { top: 550px; height: 100px }
        #many div { top: 0; height: 100px; background: #00f1; opacity: .5 }
        #above { top: 0; height: 400px; background: red; opacity: .999 }
        </style><body style="margin: 0"><div id="many"></div><script>SAY
        onresize = () => {
            many.innerHTML = "<div></div>".repeat(3000);
            const above = document.createElement("div");
            above.id = "above";
            document.body.append(above);
            onclick = () => many.replaceChildren();
        };
        onload = () => say("end");</script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    let (_, before) = say_and_look("left-out", pages, |browser| {
        make_taller(browser);
        std::thread::sleep(Duration::from_secs(2));
        let before = color(browser);
        click(browser, 300, 300);
        wait_for_color(browser, RED);
        before
    });
    assert_eq!(before, [255; 3]);
}

/// Nothing in the page changes, so there's no other reason to draw.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_still_page_fills_a_window_that_grows() {
    const PAGE: &str =
        r#"<html style="background: lime"><script>onload = () => say("end");SAY</script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    let (_, colors) = say_and_look("grows", pages, |browser| {
        wait_for_color(browser, LIME);
        make_taller(browser);
        std::thread::sleep(Duration::from_secs(2));
        [300, 850].map(|y| color_at(browser, 300, y))
    });
    assert_eq!(colors, [LIME; 2]);
}

/// Together they are larger than what the page keeps without a use for it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn many_large_drawings_all_appear() {
    let (said, row) = say_and_look(
        "large-drawings",
        &[(
            "/",
            "Content-Type: text/html",
            r#"<style>
            body { margin: 0; background: white }
            div { position: absolute; top: 0; width: 30px; height: 50px; overflow: hidden }
            main { margin-top: 100px }
            </style><body><script>SAY
            const resize = size => {
                document.querySelectorAll("img").forEach(image => {
                    image.width = image.height = size;
                });
                // This takes longer than the drawings, which are made at the same time.
                text.style.fontSize = size / 280 + "px";
            };
            (async () => {
                let images = "";
                for (let i = 0; i < 12; i++) {
                    const drawing = encodeURIComponent(
                        `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 9 9">
                        <rect width="9" height="9" fill="red" /><!--${i}--></svg>`);
                    images += `<div style="left: ${i * 40}px">
                        <img src="data:image/svg+xml,${drawing}"></div>`;
                }
                const lines = "<p>Some words that take a while.</p>".repeat(5000);
                document.body.innerHTML = images + `<main id="text">${lines}</main>`;
                for (const size of [2800, 2801, 2802]) {
                    resize(size);
                    await wait(1500);
                }
                await wait(5000);
                say("end");
            })();
            </script>"#,
        )],
        |browser| {
            let (display, root) = browser.1.connect();
            let window = window_of(&display, root, browser.0.id()).unwrap();
            let row = display.get_image(ImageFormat::Z_PIXMAP, window, 0, BAR + 25, 480, 1, !0);
            let row = row.unwrap().reply().unwrap().data;
            (0..12)
                .map(|i| <[u8; 3]>::try_from(&row[(i * 40 + 15) * 4..][..3]).unwrap())
                .collect::<Vec<_>>()
        },
    );
    assert_eq!(said, [""; 0]);
    assert_eq!(row, [[0, 0, 255]; 12]);
}

/// The page moves only in the second half.
#[test]
#[ignore = "opens a browser window"]
fn a_frame_cannot_tell_whether_the_page_around_it_moves() {
    let said = say_in_order(
        "clock",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><iframe src="FAR/frame"></iframe><script>
                setTimeout(() => {
                    requestAnimationFrame(function step() { requestAnimationFrame(step); });
                    frames[0].postMessage("", "*");
                }, 6000);
                </script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<script>SAY
                // How often the clock moves although this page draws nothing, and how long one
                // single picture takes on average.
                const measure = async () => {
                    let moves = 0;
                    let last = document.timeline.currentTime;
                    const end = performance.now() + 1500;
                    while (performance.now() < end) {
                        await wait(1);
                        moves += document.timeline.currentTime !== last;
                        last = document.timeline.currentTime;
                    }
                    let time = 0;
                    for (let i = 0; i < 40; i++) {
                        await wait(20 + i % 7);
                        const start = performance.now();
                        await new Promise(requestAnimationFrame);
                        time += performance.now() - start;
                    }
                    return [moves, time / 40];
                };
                const still = wait(1000).then(measure);
                onmessage = async () => {
                    const [moves, time] = await still;
                    const [movesThen, timeThen] = await measure();
                    say(movesThen - moves < 9 ? "same-clock" : `clock-${moves}-${movesThen}`);
                    say(Math.abs(timeThen - time) < 5 ? "same-time" : `time-${time}-${timeThen}`);
                    say("end");
                };
                </script>"#,
            ),
        ],
    );
    assert_eq!(said, ["same-clock", "same-time"]);
}

/// The person would take a dialog of a frame for one of the site in the address bar. The frame hears
/// that there is none at once, and goes on. The same goes for tabs that nobody asked for.
#[test]
#[ignore = "opens a browser window"]
fn frames_of_other_origins_show_no_dialogs() {
    let said = say_in_order(
        "dialogs",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe src="NEAR/frame">"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<script>SAY
                onload = () => {
                    alert("a");
                    say(`${confirm("a")}-${prompt("a")}-${open("/next")}`);
                    say("end");
                };
                </script>"#,
            ),
        ],
    );
    assert_eq!(said, ["false-null-null"]);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_dialog_waits_for_the_person() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<script>SAY
        onload = async () => {
            await say("end");
            document.title = "asks";
            document.title = `answers: ${confirm("a")} ${prompt("a", "b")}`;
        };</script>"#,
    )];
    say_and_look("questions", pages, |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|seen| seen.contains("asks"));
        for _ in 0..2 {
            std::thread::sleep(Duration::from_millis(1500));
            // Enter.
            type_keys(browser, &[36]);
        }
        let seen = titles.wait_for(|seen| seen.contains("answers: "));
        let is_right = (seen.last()).is_some_and(|seen| seen.contains("answers: true b"));
        assert!(is_right, "{seen:?}");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_list_closes_after_a_click_elsewhere_or_a_choice() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<body style="margin: 0"><select style="width: 100vw; height: 100vh; background: red"><option>a
        <option selected>b</select><script>SAY
        const list = document.querySelector("select");
        setInterval(() => {
            document.title = `list: ${list.matches(":open")} ${list.value}`;
        }, 20);
        onload = () => say("end");</script>"#,
    )];
    say_and_look("list", pages, |browser| {
        let titles = Titles::new(browser);
        let wait_for = |state: &str| {
            let seen = titles.wait_for(|seen| seen.contains(state));
            let is_there = seen.last().is_some_and(|seen| seen.contains(state));
            assert!(is_there, "{state} never came: {seen:?}");
        };
        wait_for("list: false b");
        wait_for_color(browser, RED);
        give_keyboard(browser);
        click(browser, 300, 300);
        wait_for("list: true b");
        click(browser, 300, 300);
        wait_for("list: false b");
        click(browser, 300, 300);
        wait_for("list: true b");
        // Up and Enter.
        std::thread::sleep(Duration::from_millis(500));
        type_keys(browser, &[111, 36]);
        wait_for("list: false a");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_calendar_fills_in_a_date() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>* { margin: 0 } html { background: red } input { display: block; width: 300px; height: 50px; border: 0 }</style>
        <input type="date" value="2026-12-30" min="2026-12-01"><input type="time">
        <input type="date" onclick="event.preventDefault()"><script>SAY
        const fields = [...document.querySelectorAll("input")];
        let heard = "";
        oninput = onchange = event => { heard += event.type[0] + (event.isTrusted ? "" : "?"); };
        const catches = act => { try { act(); return "nothing" } catch (error) { return error.name } };
        const unasked = catches(() => fields[0].showPicker());
        const hint = fields[1].matches(":placeholder-shown");
        const focus = () => fields.indexOf(document.activeElement);
        setInterval(() => {
            document.title = `${fields.map(it => it.value)}|${heard}|${focus()}|${unasked}|${hint}`;
        }, 20);
        onload = () => say("end");</script>"#,
    )];
    say_and_look("dates", pages, |browser| {
        let titles = Titles::new(browser);
        let wait_for = |state: &str| {
            let seen = titles.wait_for(|seen| seen.contains(state));
            let is_there = seen.last().is_some_and(|seen| seen.contains(state));
            assert!(is_there, "{state} never came: {seen:?}");
        };
        // Below the first field, and not on the others.
        let wait_for_calendar = |is_open: bool| {
            let end = Instant::now() + Duration::from_secs(60);
            while (color_at(browser, 100, 84 + 200) != RED) != is_open {
                assert!(Instant::now() < end, "it never got there: {is_open}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let choose = |keys: &[u8]| {
            wait_for_calendar(true);
            // What the person does right after it opened wasn't meant for it.
            rest(browser);
            type_keys(browser, keys);
            wait_for_calendar(false);
        };
        wait_for("2026-12-30,,||-1|NotAllowedError|false");
        wait_for_color(browser, RED);
        give_keyboard(browser);
        click(browser, 100, 84 + 25);
        wait_for("2026-12-30,,||0|");
        // Right and Enter.
        choose(&[114, 36]);
        wait_for("2026-12-31,,|ic|0|");
        // Escape changes nothing.
        click(browser, 100, 84 + 25);
        choose(&[114, 9]);
        click(browser, 100, 84 + 75);
        wait_for("2026-12-31,,|ic|1|");
        choose(&[9]);
        // The page keeps its own click, so the person types in the field itself.
        click(browser, 100, 84 + 125);
        wait_for("|ic|2|");
        write(browser, &[], "2027-01-02");
        wait_for("2026-12-31,,2027-01-02|");
    });
}

/// A frame of another website can't even ask.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn websites_only_do_what_the_person_allows() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>* { margin: 0 } html { background: red } iframe { display: none }</style>
            <iframe src="FAR/frame"></iframe><script>SAY
            const heard = [];
            const ask = () => Notification.requestPermission().then(it => heard.push(it));
            ask();
            const states = {};
            const look = async () => {
                for (const name of ["notifications", "geolocation", "camera"])
                    states[name] = (await navigator.permissions.query({ name })).state;
            };
            onmessage = event => heard.push("frame " + event.data);
            onclick = event => event.clientX < 300 ? ask() : navigator.geolocation.getCurrentPosition(
                () => heard.push("found"), error => heard.push(error.code));
            setInterval(async () => {
                await look();
                document.title = `${Object.values(states)}|${heard}|`;
            }, 20);
            onload = () => say("end");</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<script>Notification.requestPermission().then(it => parent.postMessage(it, "*"));</script>"#,
        ),
    ];
    say_and_look("permissions", pages, |browser| {
        let titles = Titles::new(browser);
        let wait_for = |parts: &[&str]| {
            let is_it = |seen: &str| parts.iter().all(|part| seen.contains(part));
            let seen = titles.wait_for(is_it);
            let is_there = seen.last().is_some_and(|seen| is_it(seen));
            assert!(is_there, "{parts:?} never came: {seen:?}");
        };
        let answer = |keys: &[u8]| {
            let wait = |is_open: bool| {
                let end = Instant::now() + Duration::from_secs(60);
                while (color_at(browser, 400, 100) != RED) != is_open {
                    assert!(Instant::now() < end, "it never got there: {is_open}");
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            wait(true);
            // What the person does right after it opened wasn't meant for it.
            rest(browser);
            type_keys(browser, keys);
            wait(false);
        };
        wait_for(&["prompt,prompt,prompt|", "default", "frame denied"]);
        wait_for_color(browser, RED);
        give_keyboard(browser);
        // Escape decides nothing.
        click(browser, 100, 500);
        answer(&[9]);
        wait_for(&["denied,default|"]);
        // Two times Tab, and Space.
        click(browser, 100, 500);
        answer(&[23, 23, 65]);
        wait_for(&["granted,prompt,prompt|", "default,granted|"]);
        // The box, and Escape.
        click(browser, 500, 500);
        answer(&[23, 65, 9]);
        wait_for(&["granted,denied,prompt|", "granted,1|"]);
        // Nobody is asked now.
        click(browser, 500, 500);
        wait_for(&["granted,1,1|"]);
    });
}

/// Writes settings for the system's sound library, in which the microphone is a pipe called `voice`.
#[cfg(target_os = "linux")]
fn made_up_microphone(temporary: &Path) -> PathBuf {
    let voice = temporary.join("voice");
    assert!(
        Command::new("mkfifo")
            .arg(&voice)
            .status()
            .unwrap()
            .success()
    );
    let settings = temporary.join("asound.conf");
    let text = format!(
        r#"pcm.!default {{ type asym capture.pcm {{ type plug slave {{
            format S16_LE channels 1 rate 48000
            pcm {{ type file slave.pcm {{ type null }} file "/dev/null" infile "{}" format raw }}
        }} }} }}"#,
        voice.display()
    );
    std::fs::write(&settings, text).unwrap();
    settings
}

/// Hums into the microphone whenever it's on, and says whether it is.
#[cfg(target_os = "linux")]
fn hum(temporary: &Path) -> Arc<AtomicBool> {
    let is_on = Arc::new(AtomicBool::new(false));
    let (told, voice) = (is_on.clone(), temporary.join("voice"));
    std::thread::spawn(move || {
        // This waits for somebody who listens, and the test ends the thread.
        while let Ok(mut voice) = std::fs::OpenOptions::new().write(true).open(&voice) {
            told.store(true, Ordering::Relaxed);
            let wave: Vec<u8> = (0..4800)
                .flat_map(|i| if i / 50 % 2 == 0 { 20000i16 } else { -20000 }.to_le_bytes())
                .collect();
            while voice.write_all(&wave).is_ok() {
                std::thread::sleep(Duration::from_millis(100));
            }
            told.store(false, Ordering::Relaxed);
        }
    });
    is_on
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_website_hears_the_person_only_while_they_allow_it() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>* { margin: 0 } html { background: red }</style><script>SAY
        const heard = [];
        let level = "silent", plays = "", recorded = 0, state;
        const listen = async () => {
            const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
            const [track] = stream.getTracks();
            track.onended = () => { heard.push("ended " + stream.active); level = "silent"; };
            const context = new AudioContext(), analyser = context.createAnalyser();
            context.createMediaStreamSource(stream).connect(analyser);
            const wave = new Uint8Array(analyser.fftSize);
            setInterval(() => {
                if (track.readyState !== "live") return;
                analyser.getByteTimeDomainData(wave);
                if (Math.max(...wave) > 180) level = "loud";
            }, 50);
            const sound = new Audio();
            sound.srcObject = stream;
            // Or the tab shows a sign for that, too.
            sound.muted = true;
            sound.ontimeupdate = () => plays = sound.currentTime > 0 ? "plays" : "";
            sound.play();
            const recorder = new MediaRecorder(stream);
            recorder.ondataavailable = event => recorded += event.data.size > 0;
            recorder.start();
            heard.push("on");
        };
        onclick = () => listen().catch(error => heard.push(error.name));
        onkeydown = event => {
            if (event.key === "f") document.documentElement.requestFullscreen();
            if (event.key === "r" && !event.ctrlKey) location.reload();
        };
        setInterval(async () => {
            state = (await navigator.permissions.query({ name: "microphone" })).state;
            const [device] = await navigator.mediaDevices.enumerateDevices();
            document.title = `${state}|${device.label}|${heard}|${level}|${plays}|${recorded}|`;
        }, 50);
        onload = () => say("end");</script>"#,
    )];
    say_and_look("microphone", pages, |browser| {
        let is_on = hum(&browser.2);
        let titles = Titles::new(browser);
        let wait_for = |expected: &str| {
            let seen = titles.wait_for(|seen| seen.contains(expected));
            let is_there = seen.last().is_some_and(|seen| seen.contains(expected));
            assert!(is_there, "{expected} never came: {seen:?}");
        };
        let wait_until = |what: &str, is_it: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(60);
            while !is_it() {
                assert!(Instant::now() < end, "{what}: it never got there");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let is_asked = || color_at(browser, 400, 100) != RED;
        let answer = |keys: &[u8]| {
            wait_until("a question", &is_asked);
            rest(browser);
            type_keys(browser, keys);
            wait_until("an answer", &|| !is_asked());
        };
        wait_for("prompt|||silent||");
        wait_for_color(browser, RED);
        give_keyboard(browser);
        // Escape.
        click(browser, 100, 500);
        answer(&[9]);
        wait_for("prompt||NotAllowedError|silent||");
        assert!(!is_on.load(Ordering::Relaxed));
        // Two times Tab, and Space.
        click(browser, 100, 500);
        answer(&[23, 23, 65]);
        wait_for("granted|Microphone|NotAllowedError,on|loud|plays|");
        assert!(is_on.load(Ordering::Relaxed));
        // The bar is away while the page fills the window, but the sign is there.
        // F.
        type_keys(browser, &[41]);
        wait_until("the full screen", &|| color_at(browser, 400, 75) == RED);
        wait_until("a sign", &|| color_at(browser, 764, 15) != RED);
        type_keys(browser, &[9]);
        wait_until("the bar", &|| color_at(browser, 400, 75) != RED);
        // The same if the page does it while the bar is out over it: F11, the upper edge, and F.
        type_keys(browser, &[95]);
        wait_until("a window without a bar", &|| {
            color_at(browser, 400, 75) == RED
        });
        let (display, root) = browser.1.connect();
        let to_edge = display.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, 400, 0, 0);
        to_edge.unwrap().check().unwrap();
        wait_until("the bar over it", &|| color_at(browser, 400, 75) != RED);
        type_keys(browser, &[41]);
        wait_until("the full screen", &|| color_at(browser, 400, 75) == RED);
        wait_until("a sign", &|| color_at(browser, 764, 15) != RED);
        type_keys(browser, &[9]);
        rest(browser);
        type_keys(browser, &[95]);
        wait_until("the bar", &|| color_at(browser, 400, 75) != RED);
        rest(browser);
        // The sign in the tab. The website has to ask again after that, and its recording is over.
        click(browser, 190, 22);
        wait_for("prompt||NotAllowedError,on,ended false|silent|plays|1|");
        wait_until("silence", &|| !is_on.load(Ordering::Relaxed));
        // With the box. The answer stays for the next page, but it doesn't listen by itself.
        click(browser, 100, 500);
        answer(&[23, 65, 23, 65]);
        wait_for("granted|Microphone|NotAllowedError,on,ended false,on|loud|");
        press_with_control(browser, KEY_R);
        wait_for("granted|Microphone||silent||");
        wait_until("silence", &|| !is_on.load(Ordering::Relaxed));
        click(browser, 100, 500);
        wait_for("granted|Microphone|on|loud|");
        // What the person turns off stays off, also if the page loads itself again.
        click(browser, 190, 22);
        wait_for("denied||on,ended false|silent|");
        click(browser, 100, 500);
        wait_for("denied||on,ended false,NotAllowedError|silent|");
        // R.
        type_keys(browser, &[KEY_R]);
        wait_for("denied|||silent||");
        click(browser, 100, 500);
        wait_for("denied||NotAllowedError|silent|");
        assert!(!is_on.load(Ordering::Relaxed));
        press_with_control(browser, KEY_R);
        wait_for("granted|Microphone||silent||");
        click(browser, 100, 500);
        wait_for("granted|Microphone|on|loud|");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_records_the_sound_that_it_makes() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>html { height: 100%; background: red }</style><script>SAY
        const pause = time => new Promise(done => setTimeout(done, time));
        onclick = async () => {
            onclick = null;
            const context = new AudioContext();
            const end = context.createMediaStreamDestination();
            const tone = new OscillatorNode(context, { frequency: 500 });
            tone.connect(end);
            tone.start();
            // A copy goes on without the first one.
            const stream = end.stream.clone();
            end.stream.getTracks()[0].stop();
            const recorder = new MediaRecorder(stream);
            const heard = [], parts = [];
            const over = new Promise(done => recorder.addEventListener("stop", done));
            for (const name of ["start", "pause", "resume", "dataavailable", "stop"]) {
                recorder.addEventListener(name, event => {
                    heard.push(name.slice(0, 2));
                    if (event.data) parts.push(event.data);
                });
            }
            recorder.start();
            heard.push(recorder.state.slice(0, 2));
            await pause(600);
            recorder.requestData();
            await pause(200);
            recorder.pause();
            heard.push(recorder.state.slice(0, 2));
            await pause(200);
            recorder.resume();
            await pause(600);
            recorder.stop();
            heard.push(recorder.state.slice(0, 2));
            await over;
            const file = new Blob(parts, { type: recorder.mimeType });
            const sound = await context.decodeAudioData(await file.arrayBuffer());
            // How often it goes up in a tenth of a second.
            const samples = sound.getChannelData(0).slice(sound.sampleRate * 0.3, sound.sampleRate * 0.4);
            const ups = samples.filter((value, at) => at && samples[at - 1] < 0 && value >= 0).length;
            const is_long = sound.duration > 1 && sound.duration < 3;
            const rate = new MediaRecorder(stream, { bitsPerSecond: 32000 }).audioBitsPerSecond;
            document.title = [...heard, file.type, is_long, Math.abs(ups - 50) < 3, rate].join();
        };
        onload = () => say("end");</script>"#,
    )];
    say_and_look("recorder", pages, |browser| {
        let titles = Titles::new(browser);
        wait_for_color(browser, RED);
        click(browser, 100, 500);
        let expected = "re,st,da,pa,pa,re,in,da,st,audio/webm;codecs=opus,true,true,32000 ";
        let seen = titles.wait_for(|seen| seen.contains(expected));
        let is_there = seen.last().is_some_and(|seen| seen.contains(expected));
        assert!(is_there, "{seen:?}");
    });
}

/// Two sides of a call in one page send each other messages.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn two_sides_of_a_call_send_messages() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<script>SAY
        onunhandledrejection = event => { say(`${event.reason}`); say("end"); };
        const connect = async (one, other) => {
            one.onicecandidate = event => other.addIceCandidate(event.candidate);
            other.onicecandidate = event => one.addIceCandidate(event.candidate);
            await one.setLocalDescription();
            await other.setRemoteDescription(one.localDescription);
            await other.setLocalDescription();
            await one.setRemoteDescription(other.localDescription);
        };
        const next = (target, name) =>
            new Promise(done => target.addEventListener(name, done, { once: true }));
        onload = async () => {
            const [one, other] = [new RTCPeerConnection, new RTCPeerConnection];
            const states = { signalingState: [], iceGatheringState: [], connectionState: [] };
            for (const name in states)
                one.addEventListener(name.toLowerCase() + "change", () => states[name].push(one[name]));
            let isNeeded = 0;
            one.onnegotiationneeded = () => isNeeded++;
            const chat = one.createDataChannel("chat", { protocol: "words" });
            say(chat.readyState);
            // Both sides know this one by its id, which nothing else can have.
            const known = [one, other].map(it =>
                it.createDataChannel("known", { negotiated: true, id: 5 }));
            try { one.createDataChannel("same", { negotiated: true, id: 5 }) }
            catch (error) { say(error.name) }
            const arrived = next(other, "datachannel");
            // The page can send something before it opens for it.
            other.addEventListener("datachannel", ({ channel }) => channel.send("first"), { once: true });
            const first = next(chat, "message");
            await next(one, "negotiationneeded");
            await one.createOffer();
            await connect(one, other);
            const answer = (await arrived).channel;
            say((await first).data);
            const both = next(known[1], "message");
            if (known[0].readyState != "open") await next(known[0], "open");
            known[0].send("known");
            say((await both).data);
            answer.binaryType = "blob";
            if (chat.readyState != "open") await next(chat, "open");
            const heard = [];
            const all = new Promise(done => answer.onmessage = async ({ data }) => {
                heard.push(data);
                if (heard.length == 2) done();
            });
            chat.send("h\u00e9");
            chat.send(new Uint8Array(200000).fill(7));
            await all;
            const bytes = new Uint8Array(await heard[1].arrayBuffer());
            say([heard[0] == "h\u00e9", bytes.length, bytes[199999]].join());
            say([answer.label, answer.protocol, answer.readyState, answer.id === chat.id].join());
            const reply = next(chat, "message");
            answer.send(new Uint8Array([1, 2]));
            say(new Uint8Array((await reply).data).join("+"));
            // Another one needs no new agreement.
            const second = next(one, "datachannel");
            other.createDataChannel("second");
            say([(await second).channel.label, isNeeded, ...Object.values(states)].join());
            // A new way is wanted while an offer waits for its answer, which is too late for that one.
            const user = () => one.localDescription.sdp.match(/ice-ufrag:.*/)[0];
            await one.setLocalDescription();
            one.restartIce();
            const users = [user()];
            const again = next(one, "negotiationneeded");
            await other.setRemoteDescription(one.localDescription);
            await other.setLocalDescription();
            // The other side only takes short messages now.
            const { type, sdp } = other.localDescription;
            const short = sdp.replace(/max-message-size:.*/, "max-message-size:100");
            await one.setRemoteDescription({ type, sdp: short });
            try { chat.send("x".repeat(101)) } catch (error) { say(error.name) }
            await again;
            await connect(one, other);
            say(user() != users[0]);
            const later = next(answer, "message");
            chat.send("later");
            say((await later).data);
            const names = one.localDescription.sdp.match(/candidate:.*/g).map(it => it.split(" ")[4]);
            say([names.length, names.every(it => it.endsWith(".local"))].join());
            const closed = next(answer, "close");
            chat.close();
            await closed;
            say([chat.readyState != "open", answer.readyState].join());
            one.close();
            say([one.connectionState, one.signalingState].join());
            try { one.createDataChannel("late") } catch (error) { say(error.name) }
            say("end");
        };</script>"#,
    )];
    let said = say_in_order("call-messages", pages);
    let expected = [
        "connecting",
        "OperationError",
        "first",
        "known",
        "true,200000,7",
        "chat,words,open,true",
        "1+2",
        "second,1,have-local-offer,stable,gathering,complete,connecting,connected",
        "TypeError",
        "true",
        "later",
        "1,true",
        "true,closed",
        "closed,closed",
        "InvalidStateError",
    ];
    assert_eq!(said, expected);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_knows_whether_its_tab_is_shown() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>html { height: 100%; background: red }</style><script>SAY
            const states = [document.visibilityState];
            document.onvisibilitychange = () => {
                states.push(document.visibilityState);
                document.title = states.join(" ");
                if (!document.hidden) return;
                // One that loads meanwhile knows it from the start.
                const frame = document.createElement("iframe");
                frame.src = "/frame";
                document.body.append(frame);
            };
            onmessage = ({ data }) => document.title = states.push(data) && states.join(" ");
            onload = () => say("end");
            onclick = () => open("/second");</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<script>
            const tell = () => parent.postMessage("frame-" + document.visibilityState, "*");
            tell();
            document.onvisibilitychange = tell;</script>"#,
        ),
        (
            "/second",
            "Content-Type: text/html",
            "<title>second</title><script>setTimeout(close, 1000)</script>",
        ),
    ];
    say_and_look("visibility", pages, |browser| {
        let titles = Titles::new(browser);
        wait_for_color(browser, RED);
        click(browser, 100, 500);
        let seen = titles.wait_for(|seen| seen.contains("second"));
        assert!(seen.last().unwrap().contains("second"), "{seen:?}");
        let states = [
            "visible hidden",
            "frame-hidden",
            " visible",
            "frame-visible",
        ];
        let is_there = |seen: &str| states.iter().all(|state| seen.contains(state));
        let seen = titles.wait_for(is_there);
        assert!(is_there(seen.last().unwrap()), "{seen:?}");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn calls_end_with_their_page() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<iframe src="/other"></iframe><script>SAY
            const call = new RTCPeerConnection;
            const frame = document.querySelector("iframe");
            call.onconnectionstatechange = () => {
                if (call.connectionState == "connecting") return;
                say(call.connectionState);
                if (call.connectionState == "connected") return frame.src = "/empty";
                say("end");
            };
            onload = async () => {
                const other = frame.contentWindow.call;
                call.onicecandidate = event => other.addIceCandidate(event.candidate);
                other.onicecandidate = event => call.addIceCandidate(event.candidate);
                call.createDataChannel("chat");
                await call.setLocalDescription();
                await other.setRemoteDescription(call.localDescription);
                await other.setLocalDescription();
                await call.setRemoteDescription(other.localDescription);
            };</script>"#,
        ),
        (
            "/other",
            "Content-Type: text/html",
            "<script>var call = new RTCPeerConnection;</script>",
        ),
        ("/empty", "Content-Type: text/html", ""),
    ];
    let said = say_in_order("call-end", pages);
    assert_eq!(said, ["connected", "disconnected"]);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_is_not_drawn_before_its_imported_styles() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<head><script>SAY
            const look = () => {
                if (!document.body) return requestAnimationFrame(look);
                say(getComputedStyle(document.body).color.replaceAll(" ", ""));
                say("end");
            };
            look();</script>
            <link rel="stylesheet" href="/sheet.css"></head><body>Words</body>"#,
        ),
        (
            "/sheet.css",
            "Content-Type: text/css",
            "@import '/slow.css';",
        ),
        (
            "/slow.css",
            "Content-Type: text/css",
            // One that imports those above it doesn't wait for itself.
            "@import '/sheet.css'; @import '/slow.css#self'; body { color: rgb(0, 128, 0) }",
        ),
    ];
    assert_eq!(say_in_order("imports", pages), ["rgb(0,128,0)"]);
}

/// Without an address, a call can't reach anybody.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn websites_choose_who_can_make_calls() {
    const CALL: &str = r#"<script>
        const call = new RTCPeerConnection;
        let found = 0;
        call.onicecandidate = ({ candidate }) => {
            if (candidate?.candidate) return found++;
            parent.postMessage(new URLSearchParams(location.search).get("name") + found, "*");
        };
        call.createDataChannel("chat");
        call.setLocalDescription();
        </script>"#;
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<script>SAY
            let ready = 0;
            onmessage = ({ data }) => {
                say(data);
                if (++ready == 5) say("end");
            };
            </script>
            <iframe src="OWN/call?name=own"></iframe>
            <iframe src="OWN/call?name=sandboxed" sandbox="allow-scripts"></iframe>
            <iframe src="FAR/call?name=far"></iframe>
            <iframe src="OWN/blocked?name=blocked"></iframe>
            <iframe src="OWN/allowed?name=allowed"></iframe>"#,
        ),
        ("/call", "Content-Type: text/html", CALL),
        (
            "/blocked",
            "Content-Type: text/html\r\nContent-Security-Policy: webrtc 'block'",
            CALL,
        ),
        (
            "/allowed",
            "Content-Type: text/html\r\nContent-Security-Policy: webrtc 'allow'",
            CALL,
        ),
    ];
    let said = visit("call-rules", pages);
    assert_eq!(said, ["allowed1", "blocked0", "far0", "own1", "sandboxed0"]);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn two_sides_of_a_call_hear_each_other() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>html { height: 100%; background: red }</style><script>SAY
        const all = [];
        const note = text => { all.push(text); document.title = all.join(" "); };
        onunhandledrejection = event => document.title = `${all} ${event.reason}`;
        onload = () => say("end");
        const next = (target, name) =>
            new Promise(done => target.addEventListener(name, done, { once: true }));
        onclick = async () => {
            onclick = null;
            const context = new AudioContext;
            const play = frequency => {
                const tone = new OscillatorNode(context, { frequency });
                const end = context.createMediaStreamDestination();
                tone.connect(end);
                tone.start();
                return end.stream;
            };
            // Waits until such a tone is the loudest.
            const hear = async (stream, frequency) => {
                const analyser = context.createAnalyser();
                context.createMediaStreamSource(stream).connect(analyser);
                const levels = new Uint8Array(analyser.frequencyBinCount);
                for (let tries = 0; tries < 100; tries++) {
                    await wait(50);
                    analyser.getByteFrequencyData(levels);
                    const loudest = levels.indexOf(Math.max(...levels));
                    const width = context.sampleRate / analyser.fftSize;
                    if (Math.abs(loudest * width - frequency) < 2 * width) return true;
                }
                return false;
            };
            const [one, other] = [new RTCPeerConnection, new RTCPeerConnection];
            one.onicecandidate = event => other.addIceCandidate(event.candidate);
            other.onicecandidate = event => one.addIceCandidate(event.candidate);
            const agree = async () => {
                await one.setLocalDescription();
                await other.setRemoteDescription(one.localDescription);
                await other.setLocalDescription();
                await one.setRemoteDescription(other.localDescription);
            };
            const mine = play(1000);
            const sender = one.addTrack(mine.getTracks()[0], mine);
            const theirs = play(3000);
            other.addTrack(theirs.getTracks()[0], theirs);
            const arrives = Promise.all([one, other].map(it => next(it, "track")));
            await agree();
            const tracks = await arrives;
            const [back, there] = tracks.map(event => event.streams[0]);
            note([there.id == mine.id, back.id == theirs.id, tracks[1].track.kind].join());
            note([tracks[1].transceiver.currentDirection, one.getTransceivers().length].join());
            const track = tracks[1].track;
            if (track.muted) await next(track, "unmute");
            note((await Promise.all([hear(there, 1000), hear(back, 3000)])).join());
            // They are counted once a second.
            let count;
            for (let tries = 0; tries < 30; tries++) {
                const all = [...(await other.getStats()).values()];
                count = all.find(it => it.type == "inbound-rtp" && it.packetsReceived > 20);
                if (count) break;
                await wait(100);
            }
            const mySide = await sender.getStats();
            const sent = [...mySide.values()].find(it => it.type == "outbound-rtp");
            const late = Date.now() - count.timestamp;
            const way = mySide.get(mySide.get("transport").selectedCandidatePairId);
            note([count.kind == "audio", count.trackIdentifier == track.id, count.audioLevel > 0.5,
                mySide.get(sent.codecId).mimeType == "audio/opus", late > -50 && late < 3000,
                way.state == "succeeded"].map(Number).join(""));
            await sender.replaceTrack(play(5000).getTracks()[0]);
            note(await hear(there, 5000));
            // The other side hears that it's gone.
            const mutes = next(track, "mute");
            const removed = next(there, "removetrack");
            one.removeTrack(sender);
            await agree();
            await mutes;
            note([(await removed).track == track, track.muted, track.readyState, there.getTracks().length].join());
            const ends = next(track, "ended");
            one.getTransceivers()[0].stop();
            await agree();
            await ends;
            note([track.readyState, other.getTransceivers().length].join());
            // What the page takes out of a stream stays out.
            const again = next(other, "track");
            one.addTrack(play(1000).getTracks()[0], mine);
            await agree();
            const [stream] = (await again).streams;
            stream.removeTrack(stream.getTracks()[0]);
            await agree();
            note(stream.getTracks().length);
            note("end");
        };</script>"#,
    )];
    say_and_look("call-sound", pages, |browser| {
        let titles = Titles::new(browser);
        wait_for_color(browser, RED);
        click(browser, 100, 500);
        let seen = titles.wait_for(|seen| seen.contains(" end ") || seen.contains("Error"));
        let expected =
            "true,true,audio sendrecv,1 true,true 111111 true true,true,live,0 ended,0 0 end";
        let is_right = seen.last().is_some_and(|seen| seen.contains(expected));
        assert!(is_right, "{seen:?}");
    });
}

/// A call often has its tracks only after the page shows its stream.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_media_element_plays_tracks_that_come_later() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>html { height: 100%; background: red }</style><script>SAY
        const all = [];
        const note = (...values) => {
            all.push(values.map(it => it.at ? it : Number(it)).join(""));
            document.title = all.join(" ");
        };
        onload = () => say("end");
        onclick = async () => {
            onclick = null;
            const context = new AudioContext;
            const tone = new OscillatorNode(context);
            const end = context.createMediaStreamDestination();
            tone.connect(end);
            tone.start();
            const [track] = end.stream.getTracks();
            const stream = new MediaStream;
            const player = new Audio;
            player.srcObject = stream;
            const plays = player.play();
            const moves = async () => {
                await wait(300);
                const time = player.currentTime;
                await wait(700);
                return player.currentTime > time;
            };
            note(player.readyState, await moves());
            stream.addTrack(track);
            await plays;
            note(player.readyState > 0, await moves());
            stream.removeTrack(track);
            note(await moves());
            stream.addTrack(track.clone());
            note(await moves(), player.paused);
            // It ends with all of its tracks. With autoplay, it goes on by itself.
            for (const autoplay of [false, true]) {
                player.autoplay = autoplay;
                const ends = new Promise(done => player.onended = done);
                stream.getTracks().forEach(track => track.stop());
                await ends;
                note(player.ended, player.paused);
                stream.addTrack(track.clone());
                if (!autoplay) {
                    await wait(100);
                    note(player.ended, player.paused);
                    await player.play();
                }
                note(await moves(), player.ended, player.paused);
            }
            // Nobody notices if there is a new one at once, such as from another camera.
            player.onended = () => note("ended");
            stream.getTracks().forEach(track => track.stop());
            stream.addTrack(track.clone());
            note(await moves(), player.paused);
            note("end");
        };</script>"#,
    )];
    say_and_look("later-tracks", pages, |browser| {
        let titles = Titles::new(browser);
        wait_for_color(browser, RED);
        click(browser, 100, 500);
        let seen = titles.wait_for(|seen| seen.contains(" end "));
        let expected = "00 11 0 10 11 01 100 11 100 10 end";
        let is_right = (seen.last()).is_some_and(|seen| seen.contains(expected));
        assert!(is_right, "{seen:?}");
    });
}

/// Nobody has used the page, so it can only play what has no sound.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_stream_that_gets_a_sound_later_waits_for_the_person() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<script>SAY
        const note = (...values) => say(values.map(Number).join(""));
        onunhandledrejection = event => { say(event.reason); say("end"); };
        // The other side of a call, which never comes.
        const pictures = () => new RTCPeerConnection().addTransceiver("video").receiver.track;
        const sound = () => new AudioContext().createMediaStreamDestination().stream.getTracks()[0];
        onload = async () => {
            const stream = new MediaStream([pictures()]);
            const player = document.createElement("video");
            player.srcObject = stream;
            const plays = player.play().catch(error => error.name);
            await wait(200);
            note(player.paused, player.readyState);
            stream.addTrack(sound());
            say(await plays);
            note(player.paused);
            player.muted = true;
            player.play();
            await wait(200);
            note(player.paused, player.readyState);

            // Its pictures never came, so they don't keep the sound waiting.
            const loads = new Promise(done => player.onloadedmetadata = done);
            stream.getVideoTracks()[0].stop();
            await loads;
            note(player.paused, player.readyState > 0, player.ended);
            // It ends only once.
            let ends = 0;
            player.onended = () => ends++;
            stream.addTrack(pictures());
            await wait(200);
            stream.getTracks().forEach(track => track.stop());
            await wait(500);
            note(ends, player.ended);

            // A stream that is over before it has shown anything starts with its next track.
            const other = document.createElement("video");
            other.muted = true;
            const empty = new MediaStream([pictures()]);
            other.srcObject = empty;
            other.play();
            await wait(200);
            empty.getTracks()[0].stop();
            await wait(200);
            note(other.readyState);
            const starts = new Promise(done => other.onloadedmetadata = done);
            empty.addTrack(sound());
            await starts;
            note(other.paused, other.ended);
            say("end");
        };</script>"#,
    )];
    let said = say_in_order("later-sound", pages);
    assert_eq!(
        said,
        ["00", "AbortError", "1", "00", "010", "11", "0", "00"]
    );
}

/// It wouldn't be there after an update if it was only in a file of the app.
#[test]
#[cfg(target_os = "macos")]
fn the_program_says_why_it_needs_the_camera_and_the_microphone() {
    let program = std::fs::read(env!("CARGO_BIN_EXE_rustybrowser")).unwrap();
    for name in ["NSCameraUsageDescription", "NSMicrophoneUsageDescription"] {
        let wanted = format!("<key>{name}</key><string>Websites can");
        let mut parts = program.windows(wanted.len());
        assert!(parts.any(|part| part == wanted.as_bytes()), "{name}");
    }
}

/// A page doesn't learn it from the question, or from the list of devices.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn only_a_website_that_may_look_learns_that_there_is_no_camera() {
    if Path::new("/dev/video0").exists() {
        return;
    }
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>* { margin: 0 } html { background: red }</style><script>SAY
        const heard = [];
        const look = async () => {
            const devices = await navigator.mediaDevices.enumerateDevices();
            heard.push(devices.map(device => device.kind[0] + device.label));
            document.title = heard.join();
        };
        look();
        // The browser takes the closest size that there can be.
        const video = { height: { ideal: 1e99 } };
        onclick = () => navigator.mediaDevices.getUserMedia({ audio: true, video })
            .catch(error => heard.push(error.name)).then(look);
        onload = () => say("end");</script>"#,
    )];
    say_and_look("no-camera", pages, |browser| {
        let titles = Titles::new(browser);
        let wait_for = |expected: &str| {
            let seen = titles.wait_for(|seen| seen.contains(expected));
            let is_there = seen.last().is_some_and(|seen| seen.contains(expected));
            assert!(is_there, "{expected} never came: {seen:?}");
        };
        let is_on = hum(&browser.2);
        wait_for("a,v");
        wait_for_color(browser, RED);
        give_keyboard(browser);
        for (keys, expected) in [
            (&[9][..], "NotAllowedError,a,v"),
            (&[23, 23, 65], "NotFoundError,aMicrophone,vCamera"),
        ] {
            click(browser, 100, 500);
            let end = Instant::now() + Duration::from_secs(60);
            while color_at(browser, 400, 100) == RED {
                assert!(Instant::now() < end, "it never asked");
                std::thread::sleep(Duration::from_millis(20));
            }
            rest(browser);
            type_keys(browser, keys);
            wait_for(expected);
        }
        // The microphone doesn't stay on for nobody.
        let end = Instant::now() + Duration::from_secs(60);
        while is_on.load(Ordering::Relaxed) {
            assert!(Instant::now() < end, "it's still on");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// Or the person would answer it while they see another website.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_question_goes_away_with_the_website_that_asked() {
    let html = "Content-Type: text/html";
    let page = r#"<body style="background: red"><script>SAY
        onclick = () => {
            navigator.geolocation.getCurrentPosition(() => {});
            setTimeout(() => { location = "FAR/other"; }, 2000);
        };
        onload = () => say("end");</script>"#;
    let other = r#"<body style="background: blue">"#;
    let pages = vec![("/", html, page), ("/other", html, other)];
    say_and_look("question", pages.leak(), |browser| {
        let is_covered = || color_at(browser, 400, 100) != color_at(browser, 10, 500);
        wait_for_color(browser, RED);
        click(browser, 100, 500);
        let end = Instant::now() + Duration::from_secs(60);
        while !is_covered() {
            assert!(Instant::now() < end, "it never asked");
        }
        while color_at(browser, 10, 500) != [255, 0, 0] || is_covered() {
            assert!(Instant::now() < end, "the question is still there");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// The answers under `/v5/` are the ones that Google gives if `127.0.0.1/bad/` is dangerous.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn dangerous_websites_only_open_after_a_warning() {
    const WHITE: [u8; 3] = [255; 3];
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<body style="background: red"><iframe hidden></iframe><script>SAY
            const frame = document.querySelector("iframe");
            let seen = "nothing";
            onmessage = () => { seen = "a dangerous page"; };
            onclick = event => {
                if (event.clientX > 200) { location = "FAR/bad/page"; return; }
                frame.onload = () => { document.title = `the frame shows ${seen}`; };
                frame.src = "FAR/bad/page";
            };
            onload = () => say("end");</script>"#,
        ),
        (
            "/bad/page",
            "Content-Type: text/html",
            r#"<body style="background: lime"><script>parent.postMessage("", "*");</script>"#,
        ),
        (
            "/v5/hashLists:batchGet",
            "Content-Type: application/json",
            r#"{ "hashLists": [{
                "name": "se-4b", "version": "MQ==", "minimumWaitDuration": "1800s",
                "additionsFourBytes": { "firstValue": 2949744339 },
                "sha256Checksum": "3cBHhm24Lmc2v1Ne4FR/4l0TBuiB4CIAxQN9OII7cQ4="
            }] }"#,
        ),
        (
            "/v5/hashes:search",
            "Content-Type: application/json",
            r#"{ "cacheDuration": "300s", "fullHashes": [{
                "fullHash": "r9GG017s/osyYzD8iJ+n4qVI+9p/n+/ZuCgQY382JFU=",
                "fullHashDetails": [{ "threatType": "SOCIAL_ENGINEERING" }]
            }] }"#,
        ),
    ];
    say_and_look("dangers", pages, |browser| {
        // Below the warning, and in it.
        let wait_for = |page: [u8; 3], is_asked: bool| {
            let end = Instant::now() + Duration::from_secs(60);
            while color_at(browser, 400, 500) != page
                || (color_at(browser, 548, 270) != page) != is_asked
            {
                assert!(Instant::now() < end, "{page:?} and {is_asked} never came");
                std::thread::sleep(Duration::from_millis(20));
            }
            // What the person does right after a question opened isn't meant for it.
            rest(browser);
        };
        wait_for_files(&browser.2.join("RustyBrowser/Dangers"), &["se-4b"]);
        wait_for(RED, false);
        let titles = Titles::new(browser);
        click(browser, 100, 500);
        let seen = titles.wait_for(|title| title.contains("the frame shows"));
        assert!(seen.last().unwrap().contains("nothing"), "{seen:?}");
        // There's no warning about a frame.
        wait_for(RED, false);
        click(browser, 400, 500);
        wait_for(WHITE, true);
        // Escape leads back.
        type_keys(browser, &[9]);
        wait_for(RED, false);
        click(browser, 400, 500);
        wait_for(WHITE, true);
        click(browser, 548, 270);
        wait_for(LIME, false);
    });
}

/// The frame covers what looks like its own button with a field, and leaves the keyboard where it is.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_calendar_of_a_frame_is_not_at_the_field_of_the_page() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>html { background: black } input, iframe { position: absolute; top: 0; border: 0 }
            input { left: 0; width: 200px; height: 50px } iframe { left: 500px; height: 200px }</style>
            <input type="date"><iframe src="FAR/frame"></iframe><script>SAY
            const field = document.querySelector("input");
            setInterval(() => {
                document.title = `has focus: ${document.activeElement === field} ${field.value}`;
            }, 20);
            onload = () => say("end");</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<style>* { margin: 0; background: black }
            input { width: 100vw; height: 100vh; opacity: 0 }</style>
            <input type="date" value="2026-12-30"><script>
            onmousedown = event => event.preventDefault();</script>"#,
        ),
    ];
    say_and_look("frame-date", pages, |browser| {
        wait_for_color(browser, [0; 3]);
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let is_black = |x: i16, y: i16| {
            let pixel = display.get_image(ImageFormat::Z_PIXMAP, window, x, y, 1, 1, !0);
            pixel.unwrap().reply().unwrap().data[..3] == [0; 3]
        };
        let wait_for_calendar = |x, y| {
            let end = Instant::now() + Duration::from_secs(20);
            while is_black(x, y) {
                assert!(Instant::now() < end, "there is no calendar");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let below_field = (150, 84 + 120);
        click(browser, 100, 84 + 25);
        wait_for_calendar(below_field.0, below_field.1);
        rest(browser);
        type_keys(browser, &[9]);
        rest(browser);
        assert!(is_black(below_field.0, below_field.1));
        click(browser, 650, 84 + 100);
        wait_for_calendar(650, 84 + 160);
        assert!(is_black(below_field.0, below_field.1));
        let title = title_of_window(&display, root, browser.0.id()).unwrap();
        assert!(title.contains("has focus: true"), "{title}");
    });
}

/// A list belongs to where the person pressed. The frame moves its field over the page around it, and
/// opens its list only when that page has its menu open already.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_list_of_a_frame_stays_there_and_closes_no_other() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>html { background: black }
            iframe { position: absolute; top: 0; left: 500px; height: 200px; border: 0 }</style>
            <iframe src="FAR/frame"></iframe><script>SAY
            onmessage = event => { document.title = event.data; };
            onload = () => say("end");</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<style>* { margin: 0; background: black }
            select { position: absolute; width: 100vw; height: 100vh; opacity: 0 }</style>
            <select><option>four<option>five<option>six</select><script>
            const field = document.querySelector("select");
            let count = 0;
            field.onchange = () => parent.postMessage(`frame ${field.value}`, "*");
            onmousedown = () => {
                field.style = "left: -500px; width: 200px; height: 50px";
                const end = Date.now() + (count++ ? 2000 : 0);
                while (Date.now() < end);
                setTimeout(() => { field.style = ""; }, 500);
            };</script>"#,
        ),
    ];
    say_and_look("frame-list", pages, |browser| {
        wait_for_color(browser, [0; 3]);
        let titles = Titles::new(browser);
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let is_black = |x: i16, y: i16| {
            let pixel = display.get_image(ImageFormat::Z_PIXMAP, window, x, y, 1, 1, !0);
            pixel.unwrap().reply().unwrap().data[..3] == [0; 3]
        };
        const DOWN: u8 = 116;
        const ENTER: u8 = 36;
        click(browser, 650, 84 + 100);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(is_black(150, 84 + 70), "it's over the page around it");
        type_keys(browser, &[DOWN, ENTER]);
        let is_chosen = |title: &str| title.contains("frame five");
        let seen = titles.wait_for(is_chosen);
        assert!(seen.iter().any(|title| is_chosen(title)), "{seen:?}");

        click(browser, 650, 84 + 100);
        std::thread::sleep(Duration::from_millis(500));
        click_with(browser, 3, 100, 84 + 100);
        std::thread::sleep(Duration::from_millis(1000));
        assert!(!is_black(110, 84 + 110), "the page has no menu");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!is_black(110, 84 + 110), "the frame has closed it");
        assert!(is_black(650, 84 + 100), "the frame has a list too");
    });
}

/// The pictures of it are checked in `src/over/tests.rs`.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn an_empty_tab_leads_to_the_websites_from_before() {
    const DOWN: u8 = 116;
    const ENTER: u8 = 36;
    let page = r#"<title>Birds</title><script>SAY
        onload = () => say("end");</script>"#;
    let pages = Vec::from([("/", "Content-Type: text/html", page)]).leak();
    say_and_look("start", pages, |browser| {
        let titles = Titles::new(browser);
        let wait_for = |is_it: &dyn Fn(&str) -> bool| {
            let seen = titles.wait_for(is_it);
            assert!(seen.iter().any(|title| is_it(title)), "{seen:?}");
        };
        let is_empty = |title: &str| title == "RustyBrowser";
        let is_page = |title: &str| title.contains("Birds");
        type_keys(browser, &[]);
        // The person hasn't chosen this page so far.
        write(browser, CONTROL, "d");
        rest(browser);
        type_keys(browser, &[ENTER]);

        write(browser, CONTROL, "t");
        wait_for(&is_empty);
        rest(browser);
        type_keys(browser, &[DOWN, ENTER]);
        wait_for(&is_page);

        write(browser, CONTROL, "t");
        wait_for(&is_empty);
        rest(browser);
        click(browser, 150, 84 + 116);
        wait_for(&is_page);

        // What the person types goes to the address again.
        write(browser, CONTROL, "t");
        wait_for(&is_empty);
        rest(browser);
        type_keys(browser, &[DOWN]);
        write(browser, &[], "about:blank");
        type_keys(browser, &[ENTER]);
        wait_for(&|title| title.contains("[about:blank]"));
    });
}

/// Another page can write into such a tab, so it mustn't look like an empty one of the browser.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_tab_without_an_address_says_so() {
    let page = r#"<body style="margin: 0; height: 100vh"><script>SAY
        onclick = () => {
            const tab = open("");
            tab.document.write("<p>Search");
            tab.document.close();
        };
        onload = () => say("end");</script>"#;
    let pages = Vec::from([("/", "Content-Type: text/html", page)]).leak();
    say_and_look("written-tab", pages, |browser| {
        let titles = Titles::new(browser);
        type_keys(browser, &[]);
        click(browser, 300, 300);
        let seen = titles.wait_for(|title| title.contains("[about:blank]"));
        let last = seen.last().unwrap();
        assert!(last.contains("[about:blank]"), "{seen:?}");
        write(browser, CONTROL, "t");
        let seen = titles.wait_for(|title| title == "RustyBrowser");
        assert_eq!(seen.last().unwrap(), "RustyBrowser");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_opens_one_tab_for_each_click() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<body style="margin: 0; height: 100vh"><script>SAY
            sessionStorage.setItem("kept", "yes");
            const tries = () => [open("/new"), open("/new")].map(tab => !!tab);
            onclick = () => { opened = tries(); };
            onload = () => {
                document.title = `unasked: ${tries()}`;
                say("end");
            };</script>"#,
        ),
        (
            "/new",
            "Content-Type: text/html",
            r#"<script>onload = () => setTimeout(() => {
                document.title = `new: ${opener.opened} ${sessionStorage.getItem("kept")}`;
            }, 500);</script>"#,
        ),
    ];
    say_and_look("tabs", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |start| titles.wait_for(|seen| seen.contains(start)).pop();
        let first = next("unasked: ").expect("no title");
        assert!(first.contains("unasked: false,false"), "{first}");
        click(browser, 300, 300);
        let new = next("new: ").expect("no other tab");
        assert!(new.contains("new: true,false yes"), "{new}");
    });
}

/// Without a click, the browser asks first, and a program needs a yes in any case.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn files_are_saved_after_a_click() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 } a { display: block; height: 30vh }</style>
            <a href="/one">1</a><a href="/program">2</a><a href="/two" target="_blank">3</a>
            <script>SAY
            onload = () => {
                setTimeout(() => { location = "/unasked"; }, 500);
                say("end");
            };</script>"#,
        ),
        (
            "/one",
            "Content-Type: text/html\r\nContent-Disposition: attachment; filename=../one.html",
            "one",
        ),
        ("/two", "Content-Type: application/zip", "two"),
        (
            "/program",
            "Content-Type: application/octet-stream\r\n\
             Content-Disposition: attachment; filename=code.exe",
            "code",
        ),
        ("/unasked", "Content-Type: application/zip", "unasked"),
    ];
    say_and_look("downloads", pages, |browser| {
        let folder = browser.2.join("downloads");
        let wait_for = |expected: &[&str]| wait_for_files(&folder, expected);
        let calm = || std::thread::sleep(Duration::from_secs(2));
        calm();
        // It only gets its name after a yes.
        wait_for(&["unasked.zip.part"]);
        type_keys(browser, &[9]);
        wait_for(&[]);
        click(browser, 300, 150);
        wait_for(&["one.html"]);
        assert_eq!(
            std::fs::read_to_string(folder.join("one.html")).unwrap(),
            "one"
        );
        click(browser, 300, 320);
        wait_for(&["code.exe.part", "one.html"]);
        calm();
        type_keys(browser, &[9]);
        wait_for(&["one.html"]);
        click(browser, 300, 480);
        wait_for(&["one.html", "two.zip"]);
        // The tab for it is gone, so this is the first page again.
        calm();
        click(browser, 300, 150);
        wait_for(&["one (1).html", "one.html", "two.zip"]);
    });
}

/// A page can start a file in a frame, also if a server sends that on to another site. The site of a
/// frame can't bring up the question.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn only_the_main_page_asks_to_save_files_without_a_click() {
    let html = "Content-Type: text/html";
    let zip = "Content-Type: application/zip";
    let pages = vec![
        (
            "/",
            html,
            r#"<iframe src="FAR/frame"></iframe><script>SAY
            onload = () => setTimeout(() => {
                const frame = document.createElement("iframe");
                frame.hidden = true;
                frame.src = "/away";
                document.body.append(frame);
                say("end");
            }, 3000);</script>"#,
        ),
        (
            "/frame",
            html,
            r#"<script>top.location = "OWN/top.zip";
            setTimeout(() => location = "/frame.zip", 1000);</script>"#,
        ),
        ("/away", "Location: FAR/own.zip", ""),
        ("/top.zip", zip, "top"),
        ("/frame.zip", zip, "frame"),
        ("/own.zip", zip, "own"),
    ];
    say_and_look("downloads-frames", pages.leak(), |browser| {
        let folder = browser.2.join("downloads");
        wait_for_files(&folder, &["own.zip.part"]);
    });
}

/// Neither in a tab without that sandbox, nor if the sandbox came from the server.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_sandbox_can_keep_pages_from_saving_files() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 } iframe { display: block; border: 0; width: 100vw; height: 30vh }</style>
            <iframe src="/opens" sandbox="allow-scripts allow-popups allow-popups-to-escape-sandbox"></iframe>
            <iframe src="/moves"></iframe><iframe src="/free"></iframe>
            <script>SAY
            onload = () => say("end");</script>"#,
        ),
        (
            "/opens",
            "Content-Type: text/html",
            r#"<script>onclick = () => open("/opened.zip");</script>"#,
        ),
        (
            "/moves",
            "Content-Type: text/html\r\n\
             Content-Security-Policy: sandbox allow-scripts allow-same-origin",
            r#"<script>onclick = () => { location = "/moved.zip"; };</script>"#,
        ),
        (
            "/free",
            "Content-Type: text/html",
            r#"<script>onclick = () => { location = "/free.zip"; };</script>"#,
        ),
        ("/opened.zip", "Content-Type: application/zip", "opened"),
        ("/moved.zip", "Content-Type: application/zip", "moved"),
        ("/free.zip", "Content-Type: application/zip", "free"),
    ];
    say_and_look("no_downloads", pages, |browser| {
        let folder = browser.2.join("downloads");
        std::thread::sleep(Duration::from_secs(1));
        type_keys(browser, &[]);
        click(browser, 300, 320);
        std::thread::sleep(Duration::from_secs(2));
        click(browser, 300, 480);
        wait_for_files(&folder, &["free.zip"]);
        // This comes last, because it can leave an empty tab in front.
        click(browser, 300, 150);
        std::thread::sleep(Duration::from_secs(3));
        wait_for_files(&folder, &["free.zip"]);
    });
}

/// A program that is there but waits for a yes doesn't hold up the end, and nothing is left of it.
/// Before that, an editor saves its file each time somebody presses the keys for it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn an_editor_saves_and_the_end_leaves_no_parts() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 } a { display: block; height: 30vh }</style>
            <a href="/program">1</a><a id="file" href="data:text/plain,a" download="a.txt"></a>
            <script>SAY
            onkeydown = event => {
                if (event.key != "s" || !event.ctrlKey) return;
                event.preventDefault();
                file.click();
            };
            onload = () => say("end");</script>"#,
        ),
        (
            "/program",
            "Content-Type: application/octet-stream\r\n\
             Content-Disposition: attachment; filename=code.exe",
            "code",
        ),
    ];
    say_and_look("saved-by-an-editor", pages, |browser| {
        let folder = browser.2.join("downloads");
        type_keys(browser, &[]);
        let names = ["a (1).txt", "a (2).txt", "a.txt"];
        for count in [&names[2..], &["a (1).txt", "a.txt"], &names[..]] {
            press_with_control(browser, KEY_S);
            wait_for_files(&folder, count);
        }
        click(browser, 300, 150);
        let with_part = ["a (1).txt", "a (2).txt", "a.txt", "code.exe.part"];
        wait_for_files(&folder, &with_part);
        // The list of files can also end one that waits for an answer.
        // The question belongs to its tab.
        write(browser, CONTROL, "t");
        std::thread::sleep(Duration::from_secs(1));
        write(browser, CONTROL, "j");
        std::thread::sleep(Duration::from_secs(1));
        // "Stop", below the name of the file.
        click(browser, 445, 216);
        wait_for_files(&folder, &names);
        write(browser, CONTROL, "1");
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 150);
        wait_for_files(&folder, &with_part);
        std::thread::sleep(Duration::from_secs(1));
        close_window(browser);
        std::thread::sleep(Duration::from_secs(1));
        wait_for_files(&folder, &with_part);
        // The question about closing is in front of the one about the program.
        write(browser, &[], "\n");
        // The browser ends by force after two seconds, and couldn't tidy up then.
        wait_for_files(&folder, &names);
    });
}

#[cfg(target_os = "linux")]
fn wait_for_files(folder: &Path, expected: &[&str]) {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let entries = std::fs::read_dir(folder).into_iter().flatten();
        let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.collect();
        names.sort();
        if names == expected {
            return;
        }
        assert!(Instant::now() < end, "{names:?} instead of {expected:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A page can also save what it has made itself. Files of other origins open like after any link.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn links_can_name_the_files_that_they_save() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 } a, iframe { display: block; border: 0; height: 15vh }</style>
            <a href="/text#there" download="named.txt">1</a>
            <a id="made" href="data:text/csv,a">2</a>
            <a href="/missing" download="missing.txt">3</a>
            <iframe style="width: 100%" srcdoc="<style>a { display: block; height: 100vh }</style>
                <a href='/text' download='frame.txt' onclick='setTimeout(() => {
                    this.removeAttribute(`download`);
                    this.href = `/file`;
                })'>4</a>"></iframe>
            <a href="NEAR/page" download="other.exe">5</a>
            <iframe sandbox src="/file"></iframe>
            <script>SAY
            document.title = "ready";
            made.onclick = event => {
                if (made.download) return;
                event.preventDefault();
                const link = document.createElement("a");
                link.href = URL.createObjectURL(new Blob(["blob"], { type: "text/plain" }));
                link.download = "blob";
                link.click();
                URL.revokeObjectURL(link.href);
                made.download = "data.csv";
            };
            onload = () => say("end");</script>"#,
        ),
        ("/text", "Content-Type: text/plain", "text"),
        ("/file", "Content-Type: application/x-made-up", "file"),
        (
            "/page",
            "Content-Type: text/html",
            "<script>document.title = 'opened'</script>",
        ),
    ];
    say_and_look("named", pages, |browser| {
        let folder = browser.2.join("downloads");
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(1));
        let mut expected = vec![];
        for (y, name) in [
            (120, "named.txt"),
            (200, "blob.txt"),
            (200, "data.csv"),
            (360, "frame.txt"),
        ] {
            click(browser, 300, y);
            expected.push(name);
            expected.sort_unstable();
            wait_for_files(&folder, &expected);
            // The page is still there, also in the frame.
            std::thread::sleep(Duration::from_millis(500));
        }
        let read = |name| std::fs::read_to_string(folder.join(name)).unwrap();
        assert_eq!([read("blob.txt"), read("data.csv")], ["blob", "a"]);
        for name in ["file", "file (1)"] {
            click(browser, 300, 360);
            expected.push(name);
            expected.sort_unstable();
            wait_for_files(&folder, &expected);
            std::thread::sleep(Duration::from_millis(500));
        }
        click(browser, 300, 440);
        let seen = titles.wait_for(|seen| seen.contains("opened"));
        assert!(seen.last().is_some_and(|seen| seen.contains("opened")));
        wait_for_files(&folder, &expected);
    });
}

#[cfg(target_os = "linux")]
fn make_taller(browser: &Browser) {
    let (display, root) = browser.1.connect();
    let window = window_of(&display, root, browser.0.id()).unwrap();
    let size = ConfigureWindowAux::new().height(900);
    let change = display.configure_window(window, &size).unwrap();
    change.check().unwrap();
}

#[cfg(target_os = "linux")]
const KEY_R: u8 = 27;
#[cfg(target_os = "linux")]
const KEY_S: u8 = 39;

#[cfg(target_os = "linux")]
const KEY_PLUS: u8 = 21;

#[cfg(target_os = "linux")]
fn press_with_control(browser: &Browser, key: u8) {
    let (display, root) = browser.1.connect();
    for (event, key) in [
        (KEY_PRESS_EVENT, 37),
        (KEY_PRESS_EVENT, key),
        (KEY_RELEASE_EVENT, key),
        (KEY_RELEASE_EVENT, 37),
    ] {
        let input = display.xtest_fake_input(event, key, 0, root, 0, 0, 0);
        input.unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The browser's own page shows it, which has nothing to do with the site. The keys save it without
/// a question.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn pdfs_open_in_a_page_of_their_own() {
    const PDF: &str = "%PDF-1.4
        1 0 obj <</Type /Catalog /Pages 2 0 R>> endobj
        2 0 obj <</Type /Pages /Kids [3 0 R] /Count 1>> endobj
        3 0 obj <</Type /Page /Parent 2 0 R /MediaBox [0 0 99 99]>> endobj
        4 0 obj <</Title (It opens)>> endobj
        trailer <</Root 1 0 R /Info 4 0 R>>";
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 }</style><input><iframe src="/a.pdf"></iframe>
            <script>SAY
            onload = async () => {
                say(`frame-${!document.querySelector('iframe').contentDocument}`);
                say(`file-${document.servoGetPdfFile("")}-${document.servoGetPdfFile("pdf.min.mjs")}`);
                // The focus would tell another site that there is a PDF.
                document.querySelector("input").focus();
                await wait(4000);
                say(`focus-${document.activeElement.tagName}`);
                say("end");
            };
            onclick = () => { location = "/a.pdf"; };</script>"#,
        ),
        ("/a.pdf", "Content-Type: application/pdf", PDF),
    ];
    let (said, ()) = say_and_look("pdf", pages, |browser| {
        let folder = browser.2.join("downloads");
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 600, 500);
        titles.wait_for(|title| title.contains("It opens"));
        type_keys(browser, &[]);
        press_with_control(browser, KEY_S);
        wait_for_files(&folder, &["a.pdf"]);
        assert_eq!(std::fs::read_to_string(folder.join("a.pdf")).unwrap(), PDF);
    });
    assert_eq!(said, ["frame-true", "file-null-null", "focus-INPUT"]);
}

/// Without a window for printing, the sheets become a PDF. Escape ends a job that takes long.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn pages_are_printed_with_their_styles_for_paper() {
    const KEY_P: u8 = 33;
    // Nobody has scrolled to it, and it takes a second.
    const PICTURE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"
        preserveAspectRatio="none"><rect width="1" height="1" fill="lime"/></svg>"#;
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>
            body { margin: 0; background: red }
            div { height: 100vh }
            img { position: absolute; top: 9000px; width: 100vw; height: 50vh }
            @media print { body { background: blue } div { height: 150vh } img { top: 100vh } }
        </style><div></div><img loading="lazy" src="/slow-picture"><script>SAY
        document.title = "sheets";
        // Only the browser's own page for PDFs may draw the sheets itself.
        self.pdfForPrint = { count: 3, show() {} };
        try { document.servoSetPrinting = () => true; } catch {}
        try { Object.defineProperty(document, "servoSetPrinting", { value: () => true }); } catch {}
        onload = () => say("end");
        let seen = "";
        onbeforeprint = () => { seen += "before "; };
        onafterprint = () => { seen += `after-${matchMedia("print").matches} `; };
        let clicks = 0;
        onclick = () => {
            clicks += 1;
            if (clicks == 1) return print();
            // Far more sheets than can be drawn before the key is pressed.
            document.querySelector("div").style.height = "20000vh";
            document.title = "long";
        };
        onkeydown = event => { if (event.key == "e") document.title = `seen: ${seen}`; };</script>"#,
        ),
        ("/slow-picture", "Content-Type: image/svg+xml", PICTURE),
    ];
    let (_, seen) = say_and_look("print", pages, |browser| {
        let folder = browser.2.join("downloads");
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(1));
        // Otherwise the browser asks first.
        type_keys(browser, &[]);
        click(browser, 300, 200);
        wait_for_files(&folder, &["sheets.pdf"]);
        let pdf = std::fs::read(folder.join("sheets.pdf")).unwrap();
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Count 2 "), "{}", &text[..300]);
        let pictures = pdf.windows(10).enumerate();
        let pictures = pictures.filter(|(_, it)| it == b"/DeviceRGB");
        let first_dots = pictures.map(|(picture, _)| {
            let start = pdf[picture..].windows(7).position(|it| it == b"stream\n");
            let mut dot = [0; 3];
            flate2::read::ZlibDecoder::new(&pdf[picture + start.unwrap() + 7..])
                .read_exact(&mut dot)
                .unwrap();
            dot
        });
        let first_dots: Vec<_> = first_dots.collect();
        assert_eq!(first_dots, [[0, 0, 255], [0, 255, 0]]);

        click(browser, 300, 200);
        titles.wait_for(|title| title.contains("long"));
        type_keys(browser, &[]);
        press_with_control(browser, KEY_P);
        std::thread::sleep(Duration::from_secs(1));
        // Escape, and E once the page gets keys again.
        type_keys(browser, &[9]);
        std::thread::sleep(Duration::from_secs(2));
        type_keys(browser, &[26]);
        let seen = titles.wait_for(|title| title.contains("seen: "));
        wait_for_files(&folder, &["sheets.pdf"]);
        seen
    });
    let last = seen.last().unwrap();
    assert!(
        last.contains("seen: before after-false before after-false"),
        "{seen:?}"
    );
}

/// The text of a PDF is what can be seen of the page, on each sheet. It's there in the letters of the
/// person, and not only as a picture.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_saved_as_a_pdf_has_its_text() {
    const UP: u8 = 111;
    const ENTER: u8 = 36;
    let pages = &[(
        "/",
        "Content-Type: text/html; charset=utf-8",
        r#"<title>text</title><style>div { height: 0; overflow: hidden }</style>
        <p style="position: sticky; top: 0">ab ä</p><div>x</div><p style="opacity: 0">y</p>
        <p style="color: transparent">z</p><p style="margin-top: 150vh">cb</p>
        <input type="password" value="served">
        <input type="password" style="position: fixed; top: 0; left: 0">
        <script>SAY onload = () => { scrollTo(0, 9999); say("end"); };</script>"#,
    )];
    say_and_look("save-pdf", pages, |browser| {
        let folder = browser.2.join("downloads");
        type_keys(browser, &[]);
        click(browser, 20, 84 + 10);
        write(browser, &[], "typed");
        // The browser's menu, and the third line from its end.
        click(browser, 776, 61);
        std::thread::sleep(Duration::from_millis(500));
        type_keys(browser, &[UP, UP, UP, ENTER]);
        wait_for_files(&folder, &["text.pdf"]);
        let pdf = std::fs::read(folder.join("text.pdf")).unwrap();
        let streams = pdf.windows(7).enumerate();
        let streams = streams.filter(|(at, it)| it == b"stream\n" && pdf[at - 1] == b'\n');
        let texts = streams.filter_map(|(at, _)| {
            let mut text = String::new();
            let mut stream = flate2::read::ZlibDecoder::new(&pdf[at + 7..]);
            stream.read_to_string(&mut text).ok().map(|_| text)
        });
        let texts: Vec<_> = texts.collect();
        // Numbers stand for the letters in their order, from the space on.
        let words = |text: &str| {
            let parts = text.split('<').skip(1);
            let parts = parts.filter_map(|part| part.split_once("> Tj"));
            parts.map(|(word, _)| word.to_owned()).collect::<Vec<_>>()
        };
        let [first, second, letters] = &texts[..] else {
            panic!("{texts:?}");
        };
        // The passwords are only dots.
        assert_eq!(words(first), ["010200", "04", "0505050505"]);
        assert_eq!(words(second), ["0302", "050505050505"]);
        let wanted = "6 beginbfchar\n<00> <0020>\n<01> <0061>\n<02> <0062>\n<03> <0063>\n<04> <00E4>\n<05> <25CF>\n";
        assert!(letters.contains(wanted), "{letters}");
    });
}

/// Otherwise the PDF would have a picture of the viewer.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_pdf_that_does_not_open_is_saved_as_it_is() {
    const UP: u8 = 111;
    const ENTER: u8 = 36;
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<body style="height: 100vh"><script>SAY
            onload = () => say("end");
            onclick = () => { location = "/broken.pdf"; };</script>"#,
        ),
        ("/broken.pdf", "Content-Type: application/pdf", "%PDF-1.4"),
    ];
    say_and_look("broken-pdf", pages, |browser| {
        let folder = browser.2.join("downloads");
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        std::thread::sleep(Duration::from_secs(4));
        type_keys(browser, &[]);
        click(browser, 776, 61);
        std::thread::sleep(Duration::from_millis(500));
        type_keys(browser, &[UP, UP, UP, ENTER]);
        wait_for_files(&folder, &["broken.pdf"]);
        let saved = std::fs::read(folder.join("broken.pdf")).unwrap();
        assert_eq!(saved, b"%PDF-1.4");
    });
}

/// The page behind the one that is printed keeps its size, and doesn't hear of anything.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn other_tabs_do_not_notice_that_a_page_is_printed() {
    const KEY_W: u8 = 25;
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0; height: 100vh }</style><script>SAY
            let sizes = [];
            const note = () => sizes.push(innerHeight);
            onresize = note;
            let clicks = 0;
            onclick = () => {
                clicks += 1;
                note();
                if (clicks != 2) return open("/sheets");
                document.title = `sizes: ${sizes.length} ${sizes[0] == sizes[1]}`;
                // Now the window grows while this page is behind.
                onresize = () => { document.title = `grown: ${innerHeight > sizes[0]}`; };
            };
            onload = () => say("end");</script>"#,
        ),
        (
            "/sheets",
            "Content-Type: text/html",
            r#"<title>sheets</title><body style="height: 100vh"><script>
            onclick = () => print();</script>"#,
        ),
    ];
    say_and_look("print_behind", pages, |browser| {
        let folder = browser.2.join("downloads");
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(1));
        type_keys(browser, &[]);
        click(browser, 300, 300);
        titles.wait_for(|title| title.contains("sheets"));
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        wait_for_files(&folder, &["sheets.pdf"]);
        std::thread::sleep(Duration::from_secs(1));
        press_with_control(browser, KEY_W);
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        let seen = titles.wait_for(|title| title.contains("sizes: "));
        assert!(seen.last().unwrap().contains("sizes: 2 true"), "{seen:?}");
        click(browser, 300, 300);
        titles.wait_for(|title| title.contains("sheets"));
        std::thread::sleep(Duration::from_secs(1));
        make_taller(browser);
        std::thread::sleep(Duration::from_secs(1));
        press_with_control(browser, KEY_W);
        let seen = titles.wait_for(|title| title.contains("grown: "));
        assert!(seen.last().unwrap().contains("grown: true"), "{seen:?}");
    });
}

/// Editors save in their own way with the same keys.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_person_can_save_pages_and_pictures() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 } img { display: block; width: 100vw; height: 50vh }</style>
            <img src="/picture.svg">
            <script>SAY
            document.title = "ready";
            let presses = 0;
            onkeydown = event => {
                if (event.key != "s") return;
                presses += 1;
                if (presses == 1) event.preventDefault();
            };
            onload = () => say("end");</script>"#,
        ),
        (
            "/picture.svg",
            "Content-Type: image/svg+xml",
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"></svg>"#,
        ),
    ];
    say_and_look("save", pages, |browser| {
        let folder = browser.2.join("downloads");
        Titles::new(browser);
        std::thread::sleep(Duration::from_secs(1));
        click_with(browser, 3, 300, 200);
        std::thread::sleep(Duration::from_secs(1));
        // The second line of the menu.
        click(browser, 340, 250);
        wait_for_files(&folder, &["picture.svg"]);
        // It needs the focus.
        type_keys(browser, &[]);
        for expected in [&["picture.svg"][..], &["picture.svg", "ready.html"]] {
            press_with_control(browser, KEY_S);
            std::thread::sleep(Duration::from_secs(1));
            wait_for_files(&folder, expected);
        }
    });
}

/// Also what other sites have, which the scripts of the page can't read.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_saved_page_has_everything_in_one_file() {
    const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"/>"#;
    // The page can't read it, so the file doesn't get it either.
    const SECRET: &str = r#"["i { top: 2px }"]"#;
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r##"<!DOCTYPE html><title>Notes 1/2</title><link rel="stylesheet" href="FAR/all.css">
            <link rel="stylesheet" href="http://"><link rel="stylesheet" href="/moved">
            <link rel="stylesheet" href="FAR/secret"><img src="FAR/secret">
            <style id="filled"></style><p id="host"></p><p style="mask: url(/own.svg)">kept</p>
            <picture><source srcset="/wide.svg 2x"><img src="/narrow.svg"></picture>
            <a href="next">next</a><a href="#here">here</a><input type="password" value="served">
            <input type="password" style="position: fixed; top: 0; left: 0"
                oninput="id = 'changed'">
            <canvas width="2" height="2" style="mask: url(/own.svg)"></canvas><img src="/missing.svg">
            <script>SAY
            filled.sheet.insertRule("p { color: rgb(1, 2, 3) }");
            host.attachShadow({ mode: "open" }).innerHTML = "<b>inside</b>";
            onload = () => say("end");</script>"##,
        ),
        (
            "/all.css",
            "Content-Type: text/css",
            "@import 'deep/more.css'; i { top: 1px }
            @font-face { font-family: a; src: url(unused.woff2); unicode-range: U+1F600 }",
        ),
        (
            "/deep/more.css",
            "Content-Type: text/css",
            "u { background: url(far.svg#part) }",
        ),
        ("/moved", "Location: /deep/more.css", ""),
        ("/secret", "Content-Type: application/json", SECRET),
        ("/deep/far.svg", "Content-Type: image/svg+xml", SVG),
        ("/own.svg", "Content-Type: image/svg+xml", SVG),
        ("/unused.woff2", "Content-Type: font/woff2", "font"),
        ("/wide.svg", "Content-Type: image/svg+xml", SVG),
        ("/narrow.svg", "Content-Type: image/svg+xml", SVG),
    ];
    say_and_look("save-all", pages, |browser| {
        let folder = browser.2.join("downloads");
        Titles::new(browser).wait_for(|title| title.contains("Notes"));
        type_keys(browser, &[]);
        click(browser, 20, 84 + 10);
        write(browser, &[], "typed");
        press_with_control(browser, KEY_S);
        wait_for_files(&folder, &["Notes 1_2.html"]);
        let saved = std::fs::read_to_string(folder.join("Notes 1_2.html")).unwrap();
        let has = |text: &str| assert!(saved.contains(text), "no {text} in {saved}");
        let lacks = |text: &str| assert!(!saved.contains(text), "{text} in {saved}");
        let svg = format!("data:image/svg+xml;base64,{}", BASE64_STANDARD.encode(SVG));
        has("<!DOCTYPE html>\n<meta charset=\"utf-8\">");
        has("content=\"default-src 'none';");
        has(&format!("<img srcset=\"{svg} 2x\">"));
        has(&format!("mask:&#32;url(&#34;{svg}&#34;)"));
        has("color: rgb(1, 2, 3)");
        has("<template shadowrootmode=\"open\"><b>inside</b></template>");
        has("i { top: 1px }");
        has("id=\"changed\"");
        has("/next\">next</a><a href=\"#here\">");
        has(&format!(
            "<canvas width=\"2\" height=\"2\" style=\"mask:&#32;url(&#34;{svg}&#34;)"
        ));
        has("background:&#32;url(&#34;data:image/png;base64,");
        has("/missing.svg\">");
        has("/unused.woff2");
        ["<script", "<source", "served", "typed", "top: 2px"]
            .into_iter()
            .for_each(lacks);
        lacks(&BASE64_STANDARD.encode(SECRET));
        has(&format!("<style>u {{ background: url(\"{svg}#part\") }}"));
        let import = saved.split("@import url(\"data:text/css;charset=utf-8;base64,");
        let import = import.last().unwrap().split('"').next().unwrap();
        let import = String::from_utf8(BASE64_STANDARD.decode(import).unwrap()).unwrap();
        assert_eq!(import, format!("u {{ background: url(\"{svg}#part\") }}"));
    });
}

/// A page that never says what is in it doesn't run on for that, also if its tab is closed. Until then,
/// the browser asks before it ends.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_that_hangs_is_not_saved_for_ever() {
    const KEY_W: u8 = 25;
    const ESCAPE: u8 = 9;
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<body style="margin: 0"><a href="FAR/hangs" target="_blank" rel="noopener"
            style="display: block; height: 100vh">open</a><script>SAY
            onload = () => say("end");</script>"#,
        ),
        (
            "/hangs",
            "Content-Type: text/html",
            "<title>hangs</title><script>JSON.stringify = () => { for (;;); }</script>",
        ),
    ];
    say_and_look("save-hangs", pages, |browser| {
        let id = browser.0.id().to_string();
        // What comes after the name: the state, the parent, and much later the time.
        let status = |id: &str| {
            let text = std::fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
            let rest = text.rsplit_once(") ")?.1;
            Some(rest.split(' ').map(str::to_owned).collect::<Vec<_>>())
        };
        let times = || {
            let all = std::fs::read_dir("/proc").unwrap();
            let all = all.filter_map(|entry| entry.unwrap().file_name().into_string().ok());
            let times = all.filter_map(|child| {
                let status = status(&child).filter(|status| status[1] == id)?;
                Some((child, status[11].parse::<u64>().unwrap()))
            });
            times.collect::<BTreeMap<_, _>>()
        };
        let busiest = || {
            let before = times();
            std::thread::sleep(Duration::from_secs(1));
            let after = times();
            let used = |(child, time): (String, u64)| Some((time - before.get(&child)?, child));
            // Linux counts in hundredths of a second.
            let (used, child) = after.into_iter().filter_map(used).max().unwrap();
            assert!(used > 10, "{used}");
            child
        };
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        titles.wait_for(|title| title.contains("hangs"));
        std::thread::sleep(Duration::from_secs(1));
        type_keys(browser, &[]);
        press_with_control(browser, KEY_S);
        std::thread::sleep(Duration::from_secs(1));
        press_with_control(browser, KEY_W);
        std::thread::sleep(Duration::from_secs(1));
        let hanging = busiest();
        close_window(browser);
        std::thread::sleep(Duration::from_secs(2));
        assert_ne!(status(&id).unwrap()[0], "Z");
        type_keys(browser, &[ESCAPE]);
        let end = Instant::now() + Duration::from_secs(60);
        while times().contains_key(&hanging) {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(100));
        }
        close_window(browser);
        while status(&id).is_some_and(|status| status[0] != "Z") {
            assert!(Instant::now() < end + Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!browser.2.join("downloads").exists());
    });
}

/// The page has a say in the text of the file, but not in where the parts of other sites stand. Then
/// the server is asked for the page instead.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_cannot_choose_where_saved_parts_stand() {
    macro_rules! pages_with {
        ($change:literal) => {
            &[
                (
                    "/",
                    "Content-Type: text/html",
                    concat!(
                        r#"<!DOCTYPE html><title>Notes</title><img src="FAR/picture.svg">
                        <p style="mask: url(FAR/picture.svg)"></p><script>SAY
                        const { stringify } = JSON;
                        JSON.stringify = it => stringify(it)"#,
                        $change,
                        r#"; onload = () => say("end");</script>"#,
                    ),
                ),
                (
                    "/picture.svg",
                    "Content-Type: image/svg+xml",
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="9" height="9"/>"#,
                ),
            ]
        };
    }
    let all: [&'static [(&str, &str, &str)]; 4] = [
        pages_with!(".replace('<img src=', '<img alt=')"),
        // Of the wrong kind.
        pages_with!(".replace('<p style=', '<video src=')"),
        pages_with!(".replace('<img src=', '<img style=')"),
        // Not read by all browsers in the same way.
        pages_with!(".replace('<p ', '<select><svg></svg></select><p ')"),
    ];
    for pages in all {
        say_and_look("save-moved", pages, |browser| {
            let folder = browser.2.join("downloads");
            Titles::new(browser).wait_for(|title| title.contains("Notes"));
            type_keys(browser, &[]);
            press_with_control(browser, KEY_S);
            let deadline = Instant::now() + Duration::from_secs(20);
            let saved = loop {
                let files = std::fs::read_dir(&folder).into_iter().flatten().flatten();
                let texts = files.filter_map(|file| std::fs::read_to_string(file.path()).ok());
                if let Some(text) = { texts }.find(|text| text.contains("onload")) {
                    break text;
                }
                assert!(Instant::now() < deadline, "nothing was saved");
                std::thread::sleep(Duration::from_millis(100));
            };
            assert!(!saved.contains("base64"), "{saved}");
        });
    }
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_new_tab_only_gets_what_its_link_allows() {
    macro_rules! after_click {
        ($name:literal, $rules:literal, $deed:literal) => {{
            let pages = &[
                (
                    "/",
                    concat!("Content-Type: text/html\r\n", $rules),
                    concat!(
                        r#"<body style="margin: 0"><a id="link" href="FAR/next"
                            style="display: block; height: 100vh">a</a><script nonce="a">SAY
                        onload = () => say("end");
                        link.onclick = event => {"#,
                        $deed,
                        "};</script>"
                    ),
                ),
                (
                    "/next",
                    "Content-Type: text/html",
                    "<script>document.title = `result: ${!!opener} ${origin == 'null'}`</script>",
                ),
                (
                    "/names",
                    "Content-Type: text/html",
                    "<script>let found;
                    try { found = 'secret' in opener; } catch (error) { found = error.name; }
                    document.title = `result: ${!!opener} ${'secret' in window} ${found}`</script>",
                ),
                (
                    "/late",
                    "Content-Type: text/html",
                    "<script>setInterval(async () => {
                        const heard = await (await fetch('/heard')).text();
                        if (heard.includes('late')) document.title = `result: ${heard}`;
                    }, 100)</script>",
                ),
            ];
            let (_, seen) = say_and_look($name, pages, |browser| {
                let titles = Titles::new(browser);
                std::thread::sleep(Duration::from_secs(1));
                click(browser, 300, 300);
                titles.wait_for(|seen| seen.contains("result: ")).pop()
            });
            let seen = seen.unwrap_or_default();
            let result = seen
                .split_once("result: ")
                .map_or(&*seen, |(_, result)| result);
            result.trim_end_matches(" - RustyBrowser").to_owned()
        }};
    }
    // The rules for scripts also count in an empty tab.
    assert_eq!(
        after_click!(
            "tab-rules",
            "Content-Security-Policy: script-src 'nonce-a'",
            r#"event.preventDefault();
            const tab = open("");
            tab.document.body.innerHTML = "<img src=x: onerror='opener.ran = true'>";
            setTimeout(() => tab.document.title = `result: ${!!window.ran}`, 1000);"#
        ),
        "false"
    );
    // The two tabs know nothing of each other, also after the first empty page.
    assert_eq!(
        after_click!("tab-link", "X-A: a", "link.target = '_blank';"),
        "false false"
    );
    assert_eq!(
        after_click!(
            "tab-opener",
            "X-A: a",
            "link.target = '_blank'; link.rel = 'opener';"
        ),
        "true false"
    );
    assert_eq!(
        after_click!(
            "tab-sandbox",
            "Content-Security-Policy: sandbox allow-scripts allow-popups",
            "event.preventDefault(); open('/next');"
        ),
        "true true"
    );
    // Frames of another tab are only found through that tab, and only by their own origin.
    assert_eq!(
        after_click!(
            "tab-names-far",
            "X-A: a",
            r#"event.preventDefault();
            document.body.insertAdjacentHTML("beforeend", "<iframe name=secret></iframe>");
            open("FAR/names");"#
        ),
        "true false SecurityError"
    );
    assert_eq!(
        after_click!(
            "tab-names-near",
            "X-A: a",
            r#"event.preventDefault();
            document.body.insertAdjacentHTML("beforeend", "<iframe name=secret></iframe>");
            open("/names");"#
        ),
        "true false true"
    );
    // The page in the new tab was left when it asks.
    assert_eq!(
        after_click!(
            "tab-left",
            "X-A: a",
            r#"event.preventDefault();
            const tab = open("/empty");
            setTimeout(() => {
                const ask = tab.eval("(ask => () => ask('a'))(prompt)");
                tab.location = "NEAR/late";
                setTimeout(() => say(`late-${ask()}`), 2000);
            }, 1000);"#
        ),
        "endlate-null"
    );
}

/// Pages can't find a tab that knows nothing of them, not even by its name.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn links_can_open_one_tab_after_another() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 } a { display: block; height: 45vh }</style>
            <a href="/child" target="help" rel="noopener">1</a><a id="blob" target="_blank">2</a>
            <script>SAY
            const page = `<script>fetch("OWN/say?blob" + location.hash.length, { mode: "no-cors" })
                .then(() => { if (!location.hash) { location.hash = 1; location.reload(); } })</`
                + "script>";
            blob.href = URL.createObjectURL(new Blob([page], { type: "text/html" }));
            onload = () => say("end");
            setInterval(async () => {
                const heard = await (await fetch("/heard")).text();
                document.title = `heard: ${heard}.`;
            }, 200);</script>"#,
        ),
        (
            "/child",
            "Content-Type: text/html",
            "<script>SAY say('child');</script>",
        ),
    ];
    say_and_look("tabs-by-name", pages, |browser| {
        let titles = Titles::new(browser);
        for (y, expected) in [
            (200, "heard: endchild."),
            (200, "heard: endchildchild."),
            (500, "heard: endchildchildblob0blob2."),
        ] {
            std::thread::sleep(Duration::from_secs(1));
            click(browser, 300, y);
            std::thread::sleep(Duration::from_secs(1));
            // Back to the first tab.
            write(browser, CONTROL, "1");
            let seen = titles.wait_for(|title| title.contains(expected));
            assert!(seen.last().unwrap().contains(expected), "{seen:?}");
        }
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_in_a_sandbox_cannot_move_or_close_the_tab_that_opened_it() {
    const TRIES: &str = r#"<script>
        for (const act of [() => { opener.location = "/moved"; }, () => opener.close()]) {
            try { act(); } catch {}
        }
        setTimeout(() => document.title = `tried: ${!!opener}`, 1000);</script>"#;
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            "<title>first</title><style>a { position: fixed; inset: 0 0 50% } a + a { inset: 50% 0 0 }</style>
            <a href='/boxed' target='_blank' rel='opener'>1</a>
            <a href='/free' target='_blank' rel='opener'>2</a>
            <script>SAY onload = () => say('end');</script>",
        ),
        (
            "/boxed",
            "Content-Type: text/html\r\nContent-Security-Policy: sandbox allow-scripts allow-popups",
            TRIES,
        ),
        (
            "/free",
            "Content-Type: text/html",
            r#"<script>opener.location = "/moved";
            setTimeout(() => document.title = `tried: ${!!opener}`, 1000);</script>"#,
        ),
        ("/moved", "Content-Type: text/html", "<title>moved</title>"),
    ];
    say_and_look("tab-boxed", pages, |browser| {
        let titles = Titles::new(browser);
        // Goes back to the first tab after the page that this link opens has tried it.
        let after = |y, expected: &str| {
            std::thread::sleep(Duration::from_secs(1));
            click(browser, 300, y);
            titles.wait_for(|title| title.contains("tried: true"));
            write(browser, CONTROL, "1");
            let seen = titles.wait_for(|title| title.contains(expected));
            assert!(
                seen.last().is_some_and(|title| title.contains(expected)),
                "{seen:?}"
            );
        };
        after(200, "first");
        // Without the sandbox, it can.
        after(500, "moved");
    });
}

/// The browser process has work to do for each of them.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn only_so_many_frames_can_be_inside_each_other() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<body><script>SAY
        const add = (page, address) => {
            const frame = page.createElement("iframe");
            if (address) frame.src = address;
            page.body.append(frame);
            return frame;
        };
        const first = add(document);
        let page = first.contentDocument;
        for (let depth = 1; depth < 103; depth++) {
            if (depth > 97) add(page, `OWN/say?${depth + 1}`);
            page = add(page).contentDocument;
        }
        // This also comes if some of them can't load.
        onload = async () => {
            first.remove();
            add(document, "OWN/say?after");
            await wait(1000);
            say("end");
        };</script>"#,
    )];
    let (mut said, ()) = say_and_look("frames-deep", pages, |_| ());
    said.sort();
    assert_eq!(said, ["100", "99", "after"]);
}

/// The page is back in the history, and its links still lead to pages without an origin.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_tab_is_in_its_sandbox_again_after_a_step_back() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html\r\nContent-Security-Policy: sandbox allow-scripts allow-popups",
            "<title>NEAR first got ()</title>
            <a href='/inside' target='_blank' style='position: fixed; inset: 0'>1</a>
            <script>SAY onload = () => say('end');</script>",
        ),
        (
            "/inside",
            "Content-Type: text/html",
            "<a href='/last' style='position: fixed; inset: 0'>1</a>
            <script>document.title = `inside: ${origin}`</script>",
        ),
        (
            "/last",
            "Content-Type: text/html",
            "<script>document.title = `last: ${origin}`</script>",
        ),
    ];
    say_and_look("tab-back", pages, |browser| {
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(1));
        let other = other_address(&titles);
        click(browser, 300, 300);
        titles.wait_for(|title| title.contains("inside: null"));
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{other}/last\n"));
        titles.wait_for(|title| title.contains("last: http"));
        // Alt and the left arrow.
        write(browser, &[64], "←");
        titles.wait_for(|title| title.contains("inside: null"));
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        let seen = titles.wait_for(|title| title.contains("last: "));
        assert!(seen.last().unwrap().contains("last: null"), "{seen:?}");
    });
}

/// The person sees the name of one server, so another one can't get the password.
#[test]
#[ignore = "opens a browser window"]
fn a_redirect_asks_for_no_password() {
    let said = say_in_order(
        "locked",
        &[
            ("/", "Location: NEAR/locked", ""),
            (
                "/locked",
                "Content-Type: text/html\r\nWWW-Authenticate: Basic realm=\"a\"",
                "<script>SAY say('refused'); say('end');</script>",
            ),
        ],
    );
    assert_eq!(said, ["refused"]);
}

/// The page and what others put into it don't get to know the password, wherever it was typed. It
/// opens the rest of the server without a question, also after another one was used there.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_does_not_know_the_password_that_opened_it() {
    // "a:b" and "c:d@" in Base64.
    const FIRST: &str = "Content-Type: text/html\r\nWWW-Authenticate: Basic realm=\"YTpi\"";
    const SECOND: &str = "Content-Type: text/html\r\nWWW-Authenticate: Basic realm=\"YzpkQA==\"";
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            "<script>SAY onload = async () => { await say('end'); await wait(500); location = 'locked'; };</script>",
        ),
        (
            "/locked",
            FIRST,
            r#"<a href="more">a</a><script>
            onmessage = async ({ data }) => {
                const known = [location.href, document.baseURI, document.links[0].href, data];
                const { status } = await fetch("more");
                sessionStorage.first = `${known.some(address => address.includes("@"))}-${status}`;
                location = "OWN/other".replace("//", "//c:d%40@");
            };</script>
            <iframe sandbox="allow-scripts"
                srcdoc="<script>parent.postMessage(document.baseURI, '*')</script>"></iframe>"#,
        ),
        ("/more", FIRST, ""),
        (
            "/other",
            SECOND,
            r#"<script>
            (async () => {
                const statuses = [];
                for (const address of ["other", "more", "other"]) {
                    statuses.push((await fetch(address)).status);
                }
                const { first } = sessionStorage;
                document.title = `result: ${first} ${location.href.includes("@")}-${statuses}`;
            })()</script>"#,
        ),
    ];
    let (_, seen) = say_and_look("password", pages, |browser| {
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(2));
        // A, Tab, B and Enter.
        type_keys(browser, &[38, 23, 56, 36]);
        titles.wait_for(|title| title.contains("result: "))
    });
    let last = seen.last().unwrap();
    assert!(
        last.contains("result: false-200 false-200,200,200"),
        "{seen:?}"
    );
}

/// The page before is still there when the next one asks for a password. It can change its address
/// then, or the window can only hear now that it did.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_window_for_signing_in_stays_until_there_is_an_answer() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            "<script>SAY onload = async () => {
                await say('end');
                location = 'locked';
                setTimeout(() => history.pushState(0, '', 'changed'), 1000);
            };</script>",
        ),
        (
            "/locked",
            "Content-Type: text/html\r\nWWW-Authenticate: Basic realm=\"YTpi\"",
            "<script>fetch('locked').then(({ status }) => {
                document.title = `result: ${status}`;
            });</script>",
        ),
    ];
    let (_, seen) = say_and_look("late-address", pages, |browser| {
        let titles = Titles::new(browser);
        std::thread::sleep(Duration::from_secs(3));
        // A, Tab, B and Enter.
        type_keys(browser, &[38, 23, 56, 36]);
        titles.wait_for(|title| title.contains("result: "))
    });
    assert!(seen.last().unwrap().contains("result: 200"), "{seen:?}");
}

/// Otherwise the rest of the password would go to the page that comes to the front.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_that_is_left_cannot_take_the_window_for_signing_in_away() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            "<title>NEAR first got ()</title><script>SAY
            onclick = () => open('/second');
            onload = () => say('end');</script>",
        ),
        (
            "/second",
            "Content-Type: text/html",
            "<title>second</title><script>onclick = () => setTimeout(() => {
                open('/third');
                close();
            }, 2000);</script>",
        ),
        ("/third", "Content-Type: text/html", ""),
        (
            "/locked",
            "Content-Type: text/html\r\nWWW-Authenticate: Basic realm=\"YTpi\"",
            "<title>result: open</title>",
        ),
    ];
    let (_, seen) = say_and_look("closing-page", pages, |browser| {
        let titles = Titles::new(browser);
        let other = other_address(&titles);
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        titles.wait_for(|title| title.contains("second"));
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{other}/locked\n"));
        std::thread::sleep(Duration::from_secs(3));
        // A, Tab, B and Enter.
        type_keys(browser, &[38, 23, 56, 36]);
        titles.wait_for(|title| title.contains("result: "))
    });
    assert!(
        seen.last().is_some_and(|seen| seen.contains("result: ")),
        "{seen:?}"
    );
}

/// The tab stays behind, and hears where the link was unless the link says that it shouldn't.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_middle_click_opens_a_tab_as_the_link_says() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0; background: red } a { display: block; height: 45vh }</style>
            <a href="/new?1">1</a><a href="/new?2" rel="noreferrer">2</a><script>SAY
            onstorage = ({ key, newValue }) => { document.title = `new: ${key} ${newValue}`; };
            onload = () => { document.title = "ready"; say("end"); };</script>"#,
        ),
        (
            "/new",
            "Content-Type: text/html",
            r#"<script>localStorage.setItem(location.search, !!document.referrer);</script>"#,
        ),
    ];
    say_and_look("middle", pages, |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|seen| seen.contains("ready"));
        // A click on a page that isn't drawn yet goes nowhere.
        wait_for_color(browser, RED);
        for (y, expected) in [(200, "new: ?1 true"), (500, "new: ?2 false")] {
            click_with(browser, 2, 300, y);
            let seen = titles.wait_for(|seen| seen.contains(&expected[..7]));
            let is_right = seen.last().is_some_and(|seen| seen.contains(expected));
            assert!(is_right, "{seen:?}");
        }
    });
}

/// The page around a frame doesn't want to tell where it is, and a window that the frame opens could
/// use its own size to find out.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_window_does_not_measure_the_frame_that_opened_it() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>body { margin: 0 } iframe { border: 0; width: 100vw; height: 90vh }</style>
            <iframe src="NEAR/frame"></iframe><script>SAY
            onload = () => { document.title = "ready"; say("end"); };</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<body style="margin: 0; height: 80vh"><script>
            onclick = () => open("/new");</script>"#,
        ),
        (
            "/new",
            "Content-Type: text/html",
            r#"<body><script>
            const measure = target => new Promise(done => new IntersectionObserver(([entry]) =>
                done(`${entry.isIntersecting} ${entry.intersectionRect.width > 0}`)
            ).observe(target));
            onload = async () => {
                const own = document.body.appendChild(document.createElement("p"));
                own.textContent = "text";
                const all = [await measure(own), await measure(opener.document.body)];
                document.title = `measured: ${all}`;
            };</script>"#,
        ),
    ];
    say_and_look("measure", pages, |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|seen| seen.contains("ready"));
        std::thread::sleep(Duration::from_millis(500));
        click(browser, 300, 300);
        let seen = titles.wait_for(|seen| seen.contains("measured: "));
        let is_right =
            (seen.last()).is_some_and(|seen| seen.contains("measured: true true,false false"));
        assert!(is_right, "{seen:?}");
    });
}

/// A page would have to ask the thread of the window for more, and could time the answers.
#[test]
#[ignore = "opens a browser window"]
fn a_page_only_knows_its_own_size() {
    let said = say_in_order(
        "size",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><script>SAY
            onbeforeunload = event => event.preventDefault();
            onload = async () => {
                const place = [screenX, screenY, screen.width, screen.height, outerWidth, outerHeight];
                const page = [0, 0, innerWidth, innerHeight, innerWidth, innerHeight];
                say(innerWidth > 0 && `${place}` === `${page}` ? "own-size" : `${place}`);
                await wait(1000);
                location = "/next";
            };
            </script>"#,
            ),
            (
                "/next",
                "Content-Type: text/html",
                r#"<script>SAY say("left"); say("end"); </script>"#,
            ),
        ],
    );
    assert_eq!(said, ["own-size", "left"]);
}

/// Moves all the time, and draws a large picture 50 times a second.
#[cfg(target_os = "linux")]
const PAGE_THAT_MOVES: &str = r#"<body><canvas id="canvas" width="900" height="500"></canvas><script>
SAY
const context = canvas.getContext("2d");
let steps = 0;
setInterval(() => {
context.fillStyle = steps % 2 ? "red" : "blue";
context.fillRect(0, 0, 900, 500);
document.title = `${steps} steps`;
}, 20);
requestAnimationFrame(function step() {
steps += 1;
requestAnimationFrame(step);
});
wait(3000).then(() => say("end"));
</script>"#;

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_covered_window_stands_still_and_needs_no_more_memory() {
    let pages = &[("/", "Content-Type: text/html", PAGE_THAT_MOVES)];
    let (_, steps) = say_and_look("covered", pages, |browser| {
        let process = browser.0.id();
        let (display, root) = browser.1.connect();
        let steps = || {
            let title = title_of_window(&display, root, process).unwrap();
            let words: Vec<_> = title.split(' ').collect();
            let place = words.iter().position(|word| *word == "steps").unwrap();
            words[place - 1].parse::<u64>().unwrap()
        };
        // In MB.
        let memory = || {
            let status = std::fs::read_to_string(format!("/proc/{process}/status")).unwrap();
            let line = status
                .lines()
                .find(|line| line.starts_with("VmRSS"))
                .unwrap();
            line.split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u64>()
                .unwrap()
                / 1024
        };

        let screen = &display.setup().roots[0];
        let cover = display.generate_id().unwrap();
        let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
        let values = CreateWindowAux::new().override_redirect(1);
        display
            .create_window(
                0,
                cover,
                root,
                0,
                0,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &values,
            )
            .unwrap();
        display.map_window(cover).unwrap().check().unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let before = (steps(), memory());
        std::thread::sleep(Duration::from_secs(10));
        let covered = (steps() - before.0, memory().saturating_sub(before.1));
        display.destroy_window(cover).unwrap().check().unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let shown = steps() - before.0 - covered.0;
        eprintln!("{before:?} {covered:?} {shown}");
        (covered, shown)
    });
    let ((covered, grown), shown) = steps;
    assert!(covered < 20, "{covered} steps");
    assert!(grown < 100, "{grown} MB");
    assert!(shown > 20, "{shown} steps");
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_only_caret_glides() {
    let (port, _reports) = serve();
    let temporary = temporary_folder("caret");
    let address = format!("http://localhost:{port}/caret");
    let browser = Browser::open(&address, &temporary);
    let (display, root) = browser.1.connect();
    let start = Instant::now();
    let mut places = std::collections::BTreeSet::new();
    // Without gliding, there are only the two ends.
    while places.len() < 6 && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(5));
        let Some(window) = window_of(&display, root, browser.0.id()) else {
            continue;
        };
        let _ = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
        let row = display.get_image(ImageFormat::Z_PIXMAP, window, 0, BAR + 25, 500, 1, !0);
        if let Ok(row) = row.unwrap().reply() {
            // Blue, green, red and an unused byte.
            let pixels = row.data.chunks(4).enumerate();
            let red = pixels.filter(|(_, pixel)| pixel[..3] == [0, 0, 255]);
            let red: Vec<_> = red.map(|(place, _)| place).collect();
            assert!(red.len() < 2, "more than one caret: {red:?}");
            places.extend(red);
        }
    }
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert!(places.len() >= 6, "{places:?}");
}

/// The focus goes along when the history shows another page.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn keys_reach_the_page_that_is_shown() {
    let (_, titles) = say_and_look(
        "keys",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<iframe id="frame" src="/frame"></iframe><script>SAY
            let shown = 0;
            onpageshow = async () => {
                shown += 1;
                await wait(500);
                if (shown === 1) {
                    location = "FAR/shown";
                } else if (shown === 2) {
                    frame.contentDocument.querySelector("input").focus();
                    await wait(500);
                    history.forward();
                } else {
                    document.title = `the frame got (${frame.contentWindow.keys})`;
                }
            };</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                "<input><script>var keys = ''; onkeydown = event => { keys += event.key; }</script>",
            ),
            (
                "/shown",
                "Content-Type: text/html",
                r#"<script>SAY
            let shown = 0;
            let keys = "";
            onpageshow = async () => {
                shown += 1;
                await wait(500);
                if (shown === 1) {
                    history.back();
                } else {
                    say("end");
                }
            };
            onkeydown = event => {
                keys += event.key;
                document.title = `the page got (${keys})`;
                if (event.key === "3") {
                    history.back();
                }
            };</script>"#,
            ),
        ],
        |browser| {
            let titles = Titles::new(browser);
            // The keys 1, 2 and 3.
            type_keys(browser, &[10, 11, 12]);
            titles.wait_for(|title| title.contains("the frame got"))
        },
    );
    let has = |text| titles.iter().any(|title| title.contains(text));
    assert!(has("the page got (12"), "{titles:?}");
    assert!(has("the frame got ()"), "{titles:?}");
}

/// The window's thread waits for whoever has copied something, each time that it's pasted into the
/// bar. The page must not see that.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_cannot_tell_that_the_window_is_busy() {
    const PAGE: &str = r#"<canvas id="canvas"></canvas><script>SAY
        onload = async () => {
            say("end");
            const pauses = [];
            let last = performance.now();
            const context = canvas.getContext("2d");
            onblur = () => pauses.length = 0;
            document.title = "start";
            while (pauses.length < 300) {
                await new Promise(requestAnimationFrame);
                const now = performance.now();
                pauses.push(now - last);
                // A page goes on when the browser has its new pictures.
                context.fillRect(pauses.length % 300, 0, 1, 1);
                last = now;
            }
            const long = pauses.filter(pause => pause > 25).length;
            document.title = long < 10 ? "end: even" : `end: ${long} long pauses`;
        };</script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    let (_, title) = say_and_look("busy-window", pages, |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|title| title.contains("start"));
        paste_slowly(browser, Duration::from_millis(80));
        write(browser, CONTROL, "l");
        for _ in 0..20 {
            write(browser, CONTROL, "v");
            std::thread::sleep(Duration::from_millis(150));
        }
        titles.wait_for(|title| title.contains("end")).pop()
    });
    let title = title.expect("no page");
    assert!(title.contains("even"), "{title}");
}

/// They only depend on the page itself.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn paint_times_do_not_wait_for_the_window() {
    const PAGE: &str = r#"<body><script>SAY
        const inner = `<p>text<script>new PerformanceObserver(() => parent.postMessage("", "*"))
            .observe({ type: "paint", buffered: true })<\/script>`;
        onload = async () => {
            say("end");
            document.title = "start";
            let longest = 0;
            const end = performance.now() + 6000;
            while (performance.now() < end) {
                const start = performance.now();
                const frame = Object.assign(document.createElement("iframe"), { srcdoc: inner });
                await new Promise(done => {
                    onmessage = done;
                    document.body.append(frame);
                });
                longest = Math.max(longest, performance.now() - start);
                frame.remove();
            }
            document.title = longest < 2000 ? "end: even" : `end: waited for ${longest}`;
        };</script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    let (_, title) = say_and_look("paint-times", pages, |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|title| title.contains("start"));
        paste_slowly(browser, Duration::from_secs(3));
        write(browser, CONTROL, "l");
        write(browser, CONTROL, "v");
        titles.wait_for(|title| title.contains("end")).pop()
    });
    let title = title.expect("no page");
    assert!(title.contains("even"), "{title}");
}

/// From now on, the window's thread waits this long each time that something is pasted.
#[cfg(target_os = "linux")]
fn paste_slowly(browser: &Browser, pause: Duration) {
    let (display, window) = other_window(browser);
    let clipboard = atom(&display, b"CLIPBOARD").unwrap();
    let owner = display.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME);
    owner.unwrap().check().unwrap();
    std::thread::spawn(move || {
        while let Ok(event) = display.wait_for_event() {
            let Event::SelectionRequest(asked) = event else {
                continue;
            };
            std::thread::sleep(pause);
            let (to, property, kind) = (asked.requestor, asked.property, asked.target);
            let text = display.change_property8(PropMode::REPLACE, to, property, kind, b"a");
            text.unwrap().check().unwrap();
            let answer = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: asked.time,
                requestor: to,
                selection: asked.selection,
                target: kind,
                property,
            };
            let sent = display.send_event(false, to, EventMask::NO_EVENT, answer);
            sent.unwrap().check().unwrap();
        }
    });
}

/// Gives a list the time to come out of its place. It takes no answer before it has been seen, which
/// takes longer on a busy computer. The window's thread has nothing left to do then.
#[cfg(target_os = "linux")]
fn rest(browser: &Browser) {
    std::thread::sleep(Duration::from_millis(700));
    let file = format!("/proc/{}/stat", browser.0.id());
    let end = Instant::now() + Duration::from_secs(10);
    let mut quiet = 0;
    while quiet < 10 && Instant::now() < end {
        let sleeps = std::fs::read_to_string(&file).unwrap().contains(") S ");
        quiet = if sleeps { quiet + 1 } else { 0 };
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A window ignores the keys that are down when it hears of this.
#[cfg(target_os = "linux")]
fn give_keyboard(browser: &Browser) {
    let (display, root) = browser.1.connect();
    give_keyboard_to(&display, window_of(&display, root, browser.0.id()).unwrap());
}

#[cfg(target_os = "linux")]
fn give_keyboard_to(display: &impl Connection, window: u32) {
    let focus = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
    focus.unwrap().check().unwrap();
}

/// Presses the keys with these numbers, one after the other.
#[cfg(target_os = "linux")]
fn type_keys(browser: &Browser, keys: &[u8]) {
    let (display, root) = browser.1.connect();
    give_keyboard(browser);
    std::thread::sleep(Duration::from_millis(200));
    for key in keys {
        for event in [KEY_PRESS_EVENT, KEY_RELEASE_EVENT] {
            let input = display.xtest_fake_input(event, *key, 0, root, 0, 0, 0);
            input.unwrap().check().unwrap();
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// From now on, this key only goes down once while it is held.
#[cfg(target_os = "linux")]
fn does_not_repeat(display: &impl Connection, key: u8) {
    let once = ChangeKeyboardControlAux::new()
        .key(u32::from(key))
        .auto_repeat_mode(AutoRepeatMode::OFF);
    let once = display.change_keyboard_control(&once);
    once.unwrap().check().unwrap();
}

/// A small window of another program.
#[cfg(target_os = "linux")]
fn other_window(browser: &Browser) -> (impl Connection + use<>, u32) {
    let (display, root) = browser.1.connect();
    let window = display.generate_id().unwrap();
    let options = CreateWindowAux::new();
    let class = WindowClass::INPUT_ONLY;
    let created = display.create_window(0, window, root, 0, 0, 1, 1, 0, class, 0, &options);
    created.unwrap().check().unwrap();
    display.map_window(window).unwrap().check().unwrap();
    (display, window)
}

/// Each of these pages asks for pictures faster than they can be drawn.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_next_page_does_not_wait_for_old_pictures() {
    let (_, (old_until, late)) = say_and_look(
        "old-pictures",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body style="background: #00f"><script>SAY
                for (let i = 0; i < 5; i++) {
                    const frame = document.createElement("iframe");
                    // Each one gets a process of its own.
                    frame.sandbox = "allow-scripts";
                    frame.src = "/busy";
                    document.body.append(frame);
                }
                wait(10000).then(async () => { await say("end"); location = "FAR/next"; });
                </script>"#,
            ),
            (
                "/busy",
                "Content-Type: text/html",
                r#"<style>
                div { overflow: hidden; border-radius: 1px; width: 200px; height: 100px }
                i, b { position: absolute; overflow: hidden; width: 3px; height: 3px; background: red }
                </style>
                <b id="dot"></b><script>
                let around = document.body;
                for (let i = 0; i < 100; i++) {
                    around = around.appendChild(document.createElement("div"));
                }
                for (let i = 0; i < 6000; i++) {
                    const part = around.appendChild(document.createElement("i"));
                    part.style.left = `${i % 200}px`;
                    part.innerHTML = "<b></b>";
                }
                let steps = 0;
                setInterval(() => { dot.style.left = `${steps++ % 50}px`; }, 16);
                </script>"#,
            ),
            (
                "/next",
                "Content-Type: text/html",
                r#"<body style="background: #0f0">"#,
            ),
        ],
        |browser| {
            Titles::new(browser).wait_for(|title| title.contains("127.0.0.1"));
            let start = Instant::now();
            let (display, root) = browser.1.connect();
            let mut old_until = Duration::ZERO;
            while start.elapsed() < Duration::from_secs(60) {
                let pixel = display.get_image(ImageFormat::Z_PIXMAP, root, 700, 500, 1, 1, !0);
                // Blue, green, red and an unused byte.
                match pixel.unwrap().reply().unwrap().data[..3] {
                    [255, 0, 0] => old_until = start.elapsed(),
                    [0, 255, 0] => break,
                    _ => {}
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            (old_until, start.elapsed())
        },
    );
    assert!(old_until < Duration::from_secs(1), "{old_until:?}");
    assert!(late < Duration::from_secs(5), "{late:?}");
}

/// Presses the keys for this text on an English keyboard, while others are held down.
#[cfg(target_os = "linux")]
fn write(browser: &Browser, held: &[u8], text: &str) {
    give_keyboard(browser);
    write_in_front(browser, held, text);
}

/// The same for the window that has the keyboard.
#[cfg(target_os = "linux")]
fn write_in_front(browser: &Browser, held: &[u8], text: &str) {
    const ROWS: [(u8, &str); 9] = [
        (9, "\x1b1234567890-"),
        (22, "⌫\tqwertyuiop"),
        (36, "\n"),
        (38, "asdfghjkl;'"),
        (52, "zxcvbnm,./"),
        (65, " "),
        // F2 and F7 to F9.
        (68, "②"),
        (73, "⑦⑧⑨"),
        (110, "⇱↑⇞←→⇲↓⇟⎀⌦"),
    ];
    let (display, root) = browser.1.connect();
    let send = |event, key| {
        let input = display.xtest_fake_input(event, key, 0, root, 0, 0, 0);
        input.unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    };
    for letter in text.chars() {
        let (base, held) = match letter {
            ':' => (';', &[held, &[50]].concat()[..]),
            _ => (letter, held),
        };
        let key = ROWS.iter().find_map(|(first, row)| {
            let place = row.chars().position(|it| it == base)?;
            Some(first + u8::try_from(place).unwrap())
        });
        let key = key.unwrap();
        held.iter().for_each(|key| send(KEY_PRESS_EVENT, *key));
        send(KEY_PRESS_EVENT, key);
        send(KEY_RELEASE_EVENT, key);
        held.iter().for_each(|key| send(KEY_RELEASE_EVENT, *key));
    }
}

#[cfg(target_os = "linux")]
const CONTROL: &[u8] = &[37];
#[cfg(target_os = "linux")]
const SHIFT: &[u8] = &[50];

/// Presses the left button in this place of the screen, and lets go of it.
#[cfg(target_os = "linux")]
fn click(browser: &Browser, x: i16, y: i16) {
    click_with(browser, 1, x, y);
}

/// The buttons have the numbers 1 to 3, from the left to the right.
#[cfg(target_os = "linux")]
fn click_with(browser: &Browser, button: u8, x: i16, y: i16) {
    let (display, root) = browser.1.connect();
    for (event, detail) in [
        (MOTION_NOTIFY_EVENT, 0),
        (BUTTON_PRESS_EVENT, button),
        (BUTTON_RELEASE_EVENT, button),
    ] {
        let input = display.xtest_fake_input(event, detail, 0, root, x, y, 0);
        input.unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The vault only asks about the sign-in of a website because of a page that the person chose. The
/// header `Sec-Fetch-User` says the same to servers.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn each_choice_of_the_person_is_good_for_one_page() {
    // The keys are letters like in a text.
    const PAGE: &str = r#"<!DOCTYPE html><iframe></iframe><script>
        let isReady = false, isFirst = true;
        onclick = () => {
            if (!isReady) {
                fetch("/clicked");
            } else if (isFirst) {
                isFirst = false;
                frames[0].location = "/in_frame";
                location = "/first";
            } else {
                location = "/replaced";
                location = "/last";
            }
        };
        onkeydown = ({ key }) => {
            if (key === "1") {
                isReady = true;
                fetch("/ready");
            } else if (key === "2") {
                location = "/second";
            } else if (key === "3") {
                location.hash = "part";
                location.replace("/other");
            } else if (key === "4") {
                history.back();
            }
        };
        fetch("/loaded");
        </script>"#;
    let (port, server) = listen();
    let (sender, requests) = channel();
    handle_connections(server, move |mut connection| {
        let lines = BufReader::new(connection.try_clone().unwrap()).lines();
        let lines: Vec<_> = lines
            .map_while(Result::ok)
            .take_while(|line| !line.is_empty())
            .collect();
        // Browsers may open a connection and not use it.
        let Some(path) = lines.first().and_then(|line| line.split(' ').nth(1)) else {
            return;
        };
        let is_chosen = lines
            .iter()
            .any(|line| line.eq_ignore_ascii_case("sec-fetch-user: ?1"));
        let _ = sender.send((path.to_owned(), is_chosen));
        let next = match path {
            "/link" => format!("302 Found\r\nLocation: http://127.0.0.1:{port}/on"),
            "/on" => format!("302 Found\r\nLocation: http://localhost:{port}/"),
            "/" | "/other" => "200 OK".into(),
            // The page stays open.
            _ => "204 No Content".into(),
        };
        let page = if next.starts_with("204") { "" } else { PAGE };
        let _ = write!(
            connection,
            "HTTP/1.1 {next}\r\nContent-Type: text/html\r\nCache-Control: no-store\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
    });
    let asked_for = |path: &str, time| {
        let end = Instant::now() + time;
        while let Ok((asked, is_chosen)) = requests.recv_timeout(end - Instant::now()) {
            if asked == path {
                return Some(is_chosen);
            }
        }
        None
    };
    let long = Duration::from_secs(60);

    let temporary = temporary_folder("choices");
    let browser = Browser::open(&format!("http://localhost:{port}/link"), &temporary);
    assert_eq!(asked_for("/link", long), Some(true));
    assert_eq!(asked_for("/on", long), Some(true));
    assert_eq!(asked_for("/", long), Some(false));
    asked_for("/loaded", long).unwrap();
    // It may not be drawn yet.
    let mut tries = 0..60;
    while asked_for("/clicked", Duration::from_secs(1)).is_none() {
        tries.next().expect("the page gets no clicks");
        click(&browser, 700, 500);
    }
    type_keys(&browser, &[10]);
    asked_for("/ready", long).unwrap();

    click(&browser, 700, 500);
    assert_eq!(asked_for("/first", long), Some(true));
    type_keys(&browser, &[11]);
    assert_eq!(asked_for("/second", long), Some(false));
    // The first of two addresses may be faster than the second, and then it has the click.
    let is_last_chosen = (0..5).any(|_| {
        click(&browser, 700, 500);
        asked_for("/last", long).unwrap()
    });
    assert!(is_last_chosen);
    // F5 loads the page again.
    type_keys(&browser, &[71]);
    assert_eq!(asked_for("/", long), Some(true));
    asked_for("/loaded", long).unwrap();
    // A page can go back too, so that doesn't count, although the person chose the page before.
    type_keys(&browser, &[12]);
    asked_for("/other", long).unwrap();
    asked_for("/loaded", long).unwrap();
    type_keys(&browser, &[13]);
    assert_eq!(asked_for("/", long), Some(false));
    write(&browser, CONTROL, "l");
    let address = format!("http://localhost:{port}/written\n");
    write(&browser, &[], &address);
    assert_eq!(asked_for("/written", long), Some(true));
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
}

/// Always tries to get the keyboard, and shows in its title what it got.
#[cfg(target_os = "linux")]
const PAGE_THAT_LISTENS: &str = r#"<input><script>SAY
const input = document.querySelector("input");
let keys = "";
const show = () => { document.title = `NEAR/other NAME got (${keys})`; };
onkeydown = onkeyup = ({ type, key }) => {
    if (key.length > 1) return;
    if (type === "keydown") keys += key;
    // A key that comes up without having gone down.
    else if (!keys.endsWith(key)) keys += `up-${key}`;
    show();
};
setInterval(() => { window.focus(); input.blur(); input.focus(); }, 10);
show();
setTimeout(() => say("end"), 500);
</script>"#;

#[cfg(target_os = "linux")]
fn pages_that_listen() -> Vec<(&'static str, &'static str, &'static str)> {
    let page = |name| &*PAGE_THAT_LISTENS.replace("NAME", name).leak();
    let html = "Content-Type: text/html";
    vec![("/", html, page("first")), ("/other", html, page("second"))]
}

#[cfg(target_os = "linux")]
fn wait_for_processes(browser: &Browser, expected: &[String]) {
    let start = Instant::now();
    while page_processes(browser) != expected {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the closed page goes on"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The address of the other page, which the first one has in its title.
#[cfg(target_os = "linux")]
fn other_address(titles: &Titles) -> String {
    let seen = titles.wait_for(|title| title.contains("first got ()"));
    let title = seen.last().expect("no page");
    let start = title.find("http").unwrap();
    title[start..].split(' ').next().unwrap().to_owned()
}

/// Even if another page has opened that tab.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn no_other_tab_follows_the_person_to_an_address() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<title>FAR/other first got ()</title><body style="background: red"><script>SAY
            let tab;
            onclick = () => tab = open("/new");
            setInterval(() => {
                if (!tab) return;
                tab.postMessage("", "*");
                if (tab.length === 2) say("measured");
            }, 100);
            onload = () => say("end");</script>"#,
        ),
        (
            "/new",
            "Content-Type: text/html",
            r#"<title>new</title><script>
            onpageshow = event => {
                if (!event.persisted) return;
                // It's still the same process.
                const frame = document.createElement("iframe");
                frame.src = "/frame";
                frame.onload = () => document.title = `frame: ${!!frame.contentDocument}`;
                document.body.append(frame);
            };</script>"#,
        ),
        ("/frame", "Content-Type: text/html", "a"),
        (
            "/other",
            "Content-Type: text/html",
            r#"<iframe></iframe><iframe></iframe><script>
            let heard = false;
            onmessage = () => heard = true;
            setTimeout(async () => {
                const said = await (await fetch("/said")).text();
                document.title = `result: ${!!opener} ${heard} ${said.includes("measured")}`;
            }, 4000);</script>"#,
        ),
    ];
    say_and_look("tab-left", pages, |browser| {
        let titles = Titles::new(browser);
        let other = other_address(&titles);
        wait_for_color(browser, RED);
        click(browser, 300, 300);
        titles.wait_for(|seen| seen.contains("new"));
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{other}\n"));
        let seen = titles.wait_for(|seen| seen.contains("result: "));
        let is_right = (seen.last()).is_some_and(|seen| seen.contains("result: false false false"));
        assert!(is_right, "{seen:?}");
        write(browser, &[64], "←");
        let seen = titles.wait_for(|seen| seen.contains("frame: "));
        let is_right = (seen.last()).is_some_and(|seen| seen.contains("frame: true"));
        assert!(is_right, "{seen:?}");
    });
}

/// The person has gone on from a page. It can still open tabs while the next page loads, or once the
/// person comes back to it, but those can't reach the next page.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_that_was_left_cannot_follow_the_person() {
    let html = "Content-Type: text/html";
    let first = r#"<title>FAR/OTHER first got ()</title><body style="background: red"><script>SAY
        onclick = () => open("/watches");
        onload = () => say("end");</script>"#;
    let watches = r#"<script>
        const all = new Set();
        setInterval(() => {
            opener.postMessage("", "*");
            all.add(opener.length);
            document.title = "watches " + [...all];
        }, 100);</script>"#;
    let other = r#"<iframe></iframe><iframe></iframe><script>
        let shown = 0, heard = false;
        onmessage = () => heard = true;
        onpageshow = () => setTimeout(() => document.title = `shown ${++shown} ${heard}`, 3000);
        </script>"#;
    for name in ["other", "slower"] {
        let first = first.replace("OTHER", name).leak();
        let path = format!("/{name}").leak();
        let pages = vec![
            ("/", html, &*first),
            ("/watches", html, watches),
            (path, html, other),
        ];
        say_and_look("page-left", pages.leak(), |browser| {
            let titles = Titles::new(browser);
            let next = |end: &str| {
                let seen = titles.wait_for(|seen| seen.contains(end));
                let is_there = seen.last().is_some_and(|last| last.contains(end));
                assert!(is_there, "{end} isn't in {seen:?}");
            };
            let address = other_address(&titles);
            wait_for_color(browser, RED);
            write(browser, CONTROL, "l");
            write(browser, &[], &format!("{address}\n"));
            if name == "other" {
                next("shown 1 false");
                write(browser, &[64], "←");
                wait_for_color(browser, RED);
            } else {
                // The next page isn't there yet.
                std::thread::sleep(Duration::from_secs(1));
            }
            click(browser, 300, 300);
            // It can reach the page that has opened it.
            next("watches 0");
            write(browser, CONTROL, "1");
            if name == "other" {
                write(browser, &[64], "→");
                next("shown 2 false");
            } else {
                next("shown 1 false");
            }
            write(browser, CONTROL, "2");
            let seen = titles.wait_for(|seen| seen.contains("watches"));
            let (_, frames) = seen.last().unwrap().split_once("watches").unwrap();
            assert!(!frames.contains('2'), "{seen:?}");
        });
    }
}

/// A server that refuses what another website sends the person to must be able to refuse it again.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn reloading_a_page_says_who_sent_the_person() {
    for method in ["get", "post"] {
        let first = r#"<body style="background: red"><form method="METHOD" action="FAR/other"></form>
            <script>SAY
            onclick = () => document.forms[0].submit();
            onload = () => say("end");</script>"#;
        let first = first.replace("METHOD", method).leak();
        let html = "Content-Type: text/html";
        let other = r#"<script>
            sessionStorage.loads = 1 + ~~sessionStorage.loads;
            document.title = `load ${sessionStorage.loads}: SENT-BY.`;</script>"#;
        let pages = vec![("/", html, &*first), ("/other", html, other)];
        say_and_look("reload", pages.leak(), |browser| {
            let titles = Titles::new(browser);
            wait_for_color(browser, RED);
            click(browser, 300, 300);
            let sent_by = |load: &str| {
                let seen = titles.wait_for(|seen| seen.contains(load));
                let last = seen.last().unwrap();
                last.split_once(load).expect(last).1.to_owned()
            };
            let first = sent_by("load 1: ");
            assert!(first.starts_with("cross-site http://localhost:"), "{first}");
            type_keys(browser, &[71]);
            assert_eq!(sent_by("load 2: "), first);
        });
    }
}

/// So other websites can't use what the person may do there, and a website that wants to know it
/// hears whether another one has sent the person.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn websites_hear_who_sent_the_person_and_get_the_cookies_for_that() {
    let start = r#"<body style="background: red"><script>SAY
        document.title = `home ${location.origin} `;
        onload = () => say("end");
        onclick = () => { location = "FAR/away"; };</script>"#;
    let cookies = "Content-Type: text/html\r\nSet-Cookie: strict=1; SameSite=Strict\r\n\
         Set-Cookie: lax=1; SameSite=Lax\r\nSet-Cookie: none=1; SameSite=None; Secure";
    let away = r#"<body style="background: blue"><iframe src="OWN/frame"></iframe>
        <script>
        onmessage = event => { document.title = event.data; };
        onclick = () => { location = "OWN/shown"; };</script>"#;
    let frame = r#"<script>
        const own = "COOKIES";
        document.cookie = "script=1";
        document.cookie = "all=1; SameSite=None; Secure";
        parent.postMessage(`frame ${own}, script ${document.cookie}.`, "*");</script>"#;
    let shown = r#"<script>
        sessionStorage.loads = 1 + ~~sessionStorage.loads;
        const { length } = history;
        document.title = `load ${sessionStorage.loads}, shown ${length}: COOKIES by SENT-BY.`;</script>"#;
    let html = "Content-Type: text/html";
    let pages = vec![
        ("/", cookies, start),
        ("/away", html, away),
        ("/frame", html, frame),
        ("/shown", html, shown),
    ];
    say_and_look("same-site", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        wait_for_color(browser, RED);
        let seen = titles.wait_for(|title| title.contains("home "));
        let home = seen.last().unwrap().split_once("home ").unwrap().1;
        let home = home.split(' ').next().unwrap();
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 300);
        let seen = titles.wait_for(|title| title.contains("script "));
        let expected = "frame none=1, script none=1; all=1.";
        assert!(seen.last().unwrap().contains(expected), "{seen:?}");
        wait_for_color(browser, [255, 0, 0]);
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 400);
        let shown = || {
            let seen = titles.wait_for(|title| title.contains("shown "));
            let last = seen.last().unwrap();
            last.split_once("shown ")
                .expect(last)
                .1
                .split_once('.')
                .expect(last)
                .0
                .to_owned()
        };
        assert_eq!(shown(), "3: all=1 lax=1 none=1 by cross-site http://127");

        write(browser, CONTROL, "l");
        let typed = &format!("{home}/shown\n");
        write(browser, &[], typed);
        let all = "all=1 lax=1 none=1 strict=1 by none nobody";
        assert_eq!(shown(), format!("4: {all}"));
        // The same if it's loaded again.
        type_keys(browser, &[71]);
        assert_eq!(shown(), format!("4: {all}"));
        // The first page of a tab has nothing before it.
        write(browser, CONTROL, "t");
        std::thread::sleep(Duration::from_secs(1));
        write(browser, &[], typed);
        assert_eq!(shown(), format!("1: {all}"));
    });
}

/// The website may have changed what it shows since then. A page can also have something to save.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn reloading_shows_what_the_website_has() {
    let html = r#"<body style="background: red"><script>SAY
        sessionStorage.loads = 1 + ~~sessionStorage.loads;
        document.title = `load ${sessionStorage.loads} after ${sessionStorage.asked ?? 'nothing'}`;
        onbeforeunload = () => { sessionStorage.asked = `load ${sessionStorage.loads}`; };
        onclick = () => { location = "javascript:'<title>from a script</title>'"; };
        onload = () => say("end");</script>"#;
    let pages = vec![("/", "Content-Type: text/html", html)];
    say_and_look("reload-script", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        wait_for_color(browser, RED);
        click(browser, 300, 300);
        for title in [
            "from a script",
            "load 2 after nothing",
            "load 3 after load 2",
        ] {
            let seen = titles.wait_for(|seen| seen.contains(title));
            assert!(seen.last().unwrap().contains(title), "{seen:?}");
            type_keys(browser, &[71]);
        }
    });
}

/// It wasn't kept, so it's loaded again.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_that_comes_back_still_reaches_its_opener() {
    let html = "Content-Type: text/html";
    let first = r#"<body style="background: red"><iframe></iframe><script>SAY
        onclick = () => open("FAR/opened");
        onload = () => say("end");</script>"#;
    let opened = r#"<body style="background: blue"><script>
        sessionStorage.loads = 1 + ~~sessionStorage.loads;
        onunload = () => {};
        onclick = () => { location = "/next"; };
        setInterval(() => {
            document.title = `load ${sessionStorage.loads} sees ${opener.length} frame`;
        }, 100);</script>"#;
    let pages = vec![
        ("/", html, first),
        ("/opened", html, opened),
        ("/next", html, "<title>next page</title>"),
    ];
    say_and_look("opener", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let next = |title: &str| {
            let seen = titles.wait_for(|seen| seen.contains(title));
            let is_there = seen.last().is_some_and(|last| last.contains(title));
            assert!(is_there, "{title} isn't in {seen:?}");
        };
        wait_for_color(browser, RED);
        click(browser, 300, 400);
        next("load 1 sees 1 frame");
        wait_for_color(browser, [255, 0, 0]);
        // A click that was meant for the page before doesn't count.
        std::thread::sleep(Duration::from_secs(1));
        click(browser, 300, 400);
        next("next page");
        write(browser, &[64], "←");
        next("load 2 sees 1 frame");
    });
}

/// The browser remembers the field, but that must not keep the page.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_closed_page_ends_while_its_field_has_the_keyboard() {
    let mut pages = pages_that_listen();
    // A field in this one would take the place of the other.
    pages[0].2 = r#"<script>SAY
        document.title = "NEAR/other first got ()";
        setTimeout(() => say("end"), 500);
        </script>"#;
    pages[1].2 = r#"<input oninput="document.title = `wrote (${this.value})`"><script>
        setTimeout(() => {
            document.querySelector("input").focus();
            document.title = "a field";
        }, 500);
        </script>"#;
    say_and_look("closed-field", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let address = other_address(&titles);
        let before = page_processes(browser);
        write(browser, CONTROL, "t");
        write(browser, &[], &format!("{address}\n"));
        titles.wait_for(|title| title.contains("a field"));
        write(browser, &[], "1");
        let seen = titles.wait_for(|title| title.contains("wrote (1)"));
        assert!(
            seen.last().is_some_and(|title| title.contains("wrote (1)")),
            "the field has no keyboard: {seen:?}"
        );
        assert_eq!(page_processes(browser).len(), before.len() + 1);
        write(browser, CONTROL, "w");
        wait_for_processes(browser, &before);
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn only_the_page_in_front_gets_keys() {
    say_and_look("tabs-keys", pages_that_listen().leak(), |browser| {
        let titles = Titles::new(browser);
        let expect = |text: &str| {
            let seen = titles.wait_for(|title| title.contains(text));
            assert!(
                seen.last().is_some_and(|title| title.contains(text)),
                "{text}: {seen:?}"
            );
        };
        let address = other_address(&titles);
        let before = page_processes(browser);
        write(browser, &[], "1");
        expect("first got (1)");
        // Nothing that is typed into the address field, nor the key that ends that.
        write(browser, CONTROL, "l");
        write(browser, &[], "abc\x1b");
        write(browser, CONTROL, "t");
        write(browser, &[], &format!("{address}\n"));
        expect("second got ()");
        write(browser, &[], "2");
        expect("second got (2)");
        assert_eq!(page_processes(browser).len(), before.len() + 1);

        write(browser, CONTROL, "1");
        write(browser, &[], "3");
        write(browser, CONTROL, "2");
        write(browser, &[], "4");
        expect("second got (24)");
        write(browser, CONTROL, "w");
        write(browser, &[], "5");
        expect("first got (135)");
        wait_for_processes(browser, &before);
    });
}

/// Otherwise a key that is held down while the window loses the keyboard for a moment would count as
/// pressed again.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_held_key_counts_once() {
    // The letters a and b.
    const A: u8 = 38;
    const B: u8 = 56;
    let page = r#"<script>SAY
        let keys = "";
        let repeats = 0;
        onkeydown = ({ key, repeat }) => {
            if (repeat) repeats += 1;
            else keys += key;
            document.title = `got (${keys}) ${repeats}`;
        };
        document.title = "got ()";
        say("end");
        </script>"#;
    let page = [("/", "Content-Type: text/html", page)];
    let (_, titles) = say_and_look("held-key", page.to_vec().leak(), |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|title| title.contains("got ()"));
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let give_keyboard_to = |window| {
            let focus = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
            focus.unwrap().check().unwrap();
            std::thread::sleep(Duration::from_millis(500));
        };
        let input = |event| {
            let input = display.xtest_fake_input(event, A, 0, root, 0, 0, 0);
            input.unwrap().check().unwrap();
        };
        // The first one may come before the window knows that it has the keyboard.
        for _ in 0..2 {
            type_keys(browser, &[B]);
            titles.wait_for(|title| title.contains("got ("));
        }
        input(KEY_PRESS_EVENT);
        titles.wait_for(|title| title.contains("a) 3"));
        give_keyboard_to(root);
        while titles.0.recv_timeout(Duration::from_millis(500)).is_ok() {}
        give_keyboard_to(window);
        // It repeats again.
        titles.wait_for(|title| title.contains("got ("));
        input(KEY_RELEASE_EVENT);
        type_keys(browser, &[A, B]);
        titles.wait_for(|title| title.contains("ab)"))
    });
    assert!(titles.last().unwrap().contains("baab)"), "{titles:?}");
}

/// It could be the last letter of a password for the vault, or tell that a click has closed a list of
/// the browser.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_only_hears_what_goes_down_in_it_come_up() {
    // The letters z and x.
    const Z: u8 = 52;
    const X: u8 = 53;
    let page = r#"<body style="margin: 0; height: 100vh">
        <select style="width: 100vw; height: 40vh"><option>a</select><script>SAY
        let seen = "";
        for (const name of ["keydown", "keyup", "mousedown", "mouseup"])
            addEventListener(name, ({ key, target }) => {
                seen += `${name.replace(/key|mouse/, "")} ${key ?? target.localName}, `;
            });
        const list = document.querySelector("select");
        setInterval(() => { document.title = `${list.matches(":open")} (${seen})`; }, 20);
        onload = () => say("end");</script>"#;
    let page = [("/", "Content-Type: text/html", page)];
    let (_, titles) = say_and_look("going-up", page.to_vec().leak(), |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|title| title.contains("false ()"));
        // Opens the list, closes it, and is an ordinary click.
        click(browser, 300, 150);
        titles.wait_for(|title| title.contains("true ("));
        click(browser, 300, 500);
        click(browser, 300, 500);
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        // Otherwise it could go down again in the page.
        does_not_repeat(&display, Z);
        for (focus, event) in [(root, KEY_PRESS_EVENT), (window, KEY_RELEASE_EVENT)] {
            let focus = display.set_input_focus(InputFocus::PARENT, focus, x11rb::CURRENT_TIME);
            focus.unwrap().check().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let input = display.xtest_fake_input(event, Z, 0, root, 0, 0, 0);
            input.unwrap().check().unwrap();
        }
        type_keys(browser, &[X]);
        titles.wait_for(|title| title.contains("up x"))
    });
    let seen = titles.last().unwrap();
    let rest = seen.replace("down body, up body, ", "");
    assert!(rest.contains("down x, up x, )"), "{seen}");
    assert!(
        !rest.contains("up body") && !rest.contains("up z"),
        "{seen}"
    );
}

/// Also if something else is in front by then, or was there in between.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn what_goes_down_in_a_page_comes_up_there_or_nowhere() {
    // The letters z and x.
    const Z: u8 = 52;
    const X: u8 = 53;
    let page = r#"<body style="margin: 0; height: 100vh">
        <select style="width: 100vw; height: 40vh"><option>a</select><script>SAY
        let seen = "";
        for (const name of ["keydown", "keyup", "mousedown", "mouseup"])
            addEventListener(name, ({ key, target, repeat }) => {
                if (!repeat) seen += `${name.replace(/key|mouse/, "")} ${key ?? target.localName}, `;
            });
        const isFirst = location.pathname === "/";
        addEventListener("mousedown", ({ target }) => {
            if (isFirst && target.localName === "body") open("/second");
        });
        const list = document.querySelector("select");
        setInterval(() => {
            document.title = `${isFirst ? "first" : "second"} ${list.matches(":open")} (${seen})`;
        }, 20);
        onload = () => isFirst && say("end");</script>"#;
    let page = ["/", "/second"].map(|path| (path, "Content-Type: text/html", page));
    let (_, seen) = say_and_look("coming-up", page.to_vec().leak(), |browser| {
        let titles = Titles::new(browser);
        let wait_for = |state: &str| {
            let seen = titles.wait_for(|title| title.contains(state));
            seen.last().cloned().unwrap_or_default()
        };
        wait_for("first false ()");
        let (display, root) = browser.1.connect();
        let input = |event, detail, y| {
            let input = display.xtest_fake_input(event, detail, 0, root, 300, y, 0);
            input.unwrap().check().unwrap();
        };
        // Gives the window the keyboard.
        type_keys(browser, &[X]);
        input(KEY_PRESS_EVENT, Z, 0);
        wait_for("down z");
        click(browser, 300, 150);
        wait_for("first true");
        // The key repeats while the list is open.
        std::thread::sleep(Duration::from_millis(1500));
        input(KEY_RELEASE_EVENT, Z, 0);
        let first = wait_for("up z");
        click(browser, 300, 500);
        wait_for("first false");

        does_not_repeat(&display, Z);
        input(KEY_PRESS_EVENT, Z, 0);
        input(MOTION_NOTIFY_EVENT, 0, 500);
        input(BUTTON_PRESS_EVENT, 1, 500);
        wait_for("second false ()");
        input(BUTTON_RELEASE_EVENT, 1, 500);
        input(KEY_RELEASE_EVENT, Z, 0);
        std::thread::sleep(Duration::from_millis(500));
        type_keys(browser, &[X]);
        [first, wait_for("up x")]
    });
    assert!(
        seen[0].contains("up z, ") && seen[1].contains("(down x, up x, )"),
        "{seen:?}"
    );
}

/// The window only hears that it has the keyboard when the keys are down already.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_shortcut_works_right_after_the_window_got_the_keyboard() {
    const T: u8 = 28;
    let page = r#"<title>first got ()</title><script>SAY say("end");</script>"#;
    let page = [("/", "Content-Type: text/html", page)];
    let (_, titles) = say_and_look("quick-key", page.to_vec().leak(), |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|title| title.contains("first"));
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let input = |event, key| {
            let input = display.xtest_fake_input(event, key, 0, root, 0, 0, 0);
            input.unwrap().check().unwrap();
        };
        let focus = display.set_input_focus(InputFocus::PARENT, root, x11rb::CURRENT_TIME);
        focus.unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        display.grab_server().unwrap().check().unwrap();
        let focus = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
        focus.unwrap().check().unwrap();
        input(KEY_PRESS_EVENT, CONTROL[0]);
        input(KEY_PRESS_EVENT, T);
        display.ungrab_server().unwrap().check().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        input(KEY_RELEASE_EVENT, T);
        input(KEY_RELEASE_EVENT, CONTROL[0]);
        titles.wait_for(|title| !title.contains("first"))
    });
    let last = titles.last();
    assert!(
        last.is_some_and(|title| !title.contains("first")),
        "{titles:?}"
    );
}

/// A page that fills the screen gets the clicks below the bar, counted from its own corner.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn clicks_on_the_bar_do_not_reach_the_page() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<body style="height: 3000px"><script>SAY
        let clicks = "";
        onmousedown = onmouseup = ({ clientX, clientY }) => {
            clicks += `${clientX},${clientY} `;
            document.title = `clicks: ${clicks}`;
        };
        setTimeout(() => say("end"), 500);</script>"#,
    )];
    let (_, titles) = say_and_look("tabs-clicks", pages, |browser| {
        let titles = Titles::new(browser);
        for y in [20, 60, BAR - 1, BAR, BAR + 100] {
            click(browser, 300, y);
        }
        titles.wait_for(|title| title.matches("300,100").count() == 2)
    });
    let last = titles.last().unwrap();
    assert!(
        last.contains("clicks: 300,0 300,0 300,100 300,100"),
        "{titles:?}"
    );
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_crash_in_a_tab_leaves_the_others_alone() {
    let mut pages = pages_that_listen();
    pages[1].2 = format!("<body><script>{CRASH}</script>").leak();
    say_and_look("tabs-crash", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let address = other_address(&titles);
        let before = page_processes(browser);
        write(browser, CONTROL, "t");
        write(browser, &[], &format!("{address}\n"));
        let seen = titles.wait_for(|title| title.contains("This page crashed"));
        assert!(
            seen.last().unwrap().contains("This page crashed"),
            "{seen:?}"
        );
        write(browser, CONTROL, "1");
        write(browser, &[], "1");
        let seen = titles.wait_for(|title| title.contains("first got (1)"));
        assert!(seen.last().unwrap().contains("first got (1)"), "{seen:?}");
        assert!(page_processes(browser).contains(&before[0]));
        // And the tab with the crash takes a new address.
        write(browser, CONTROL, "2");
        write(browser, CONTROL, "l");
        let address = address.replace("/other", "/");
        write(browser, &[], &format!("{address}\n"));
        let seen = titles.wait_for(|title| title.contains("first got ()"));
        assert!(seen.last().unwrap().contains("first got ()"), "{seen:?}");
    });
}

/// Shows an empty page in this color over TLS, with one way to exchange keys. A key that goes down
/// there leads to `next`, and a click changes the color.
#[cfg(target_os = "linux")]
fn serve_securely(
    exchange: &'static dyn rustls::crypto::SupportedKxGroup,
    color: &str,
    next: &str,
) -> String {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![exchange];
    // An Ed25519 key that is no secret.
    let mut key = b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20".to_vec();
    key.extend([1; 32]);
    let certificate = CertificateDer::from_pem_slice(include_bytes!("tls.crt")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], PrivatePkcs8KeyDer::from(key).into())
        .unwrap();
    let config = Arc::new(config);
    let page = format!(
        r#"<body style="background: {color}"><script>
        onkeydown = () => location = "{next}";
        onmousedown = () => document.body.style.background = "magenta";</script>"#
    );
    let answer = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("https://{}/", server.local_addr().unwrap());
    std::thread::spawn(move || {
        for connection in server.incoming().map_while(Result::ok) {
            let (config, answer) = (config.clone(), answer.clone());
            std::thread::spawn(move || {
                let tls = rustls::ServerConnection::new(config).unwrap();
                let mut connection = BufReader::new(rustls::StreamOwned::new(tls, connection));
                let mut line = String::new();
                // The browser may also connect without asking for anything.
                while connection
                    .read_line(&mut line)
                    .is_ok_and(|length| length > 2)
                {
                    line.clear();
                }
                let _ = connection.get_mut().write_all(answer.as_bytes());
                connection.get_mut().conn.send_close_notify();
                let _ = connection.get_mut().flush();
            });
        }
    });
    address
}

/// The color of the page in the middle of the window, how high the bar is there, and the colors of
/// the lock.
#[cfg(target_os = "linux")]
fn page_and_lock(
    display: &impl Connection,
    root: u32,
    process: u32,
) -> ([u8; 3], usize, Vec<[u8; 3]>) {
    const WIDTH: usize = 400;
    let Some(window) = window_of(display, root, process) else {
        return Default::default();
    };
    // All in one picture, because the next one can show another page.
    let format = ImageFormat::Z_PIXMAP;
    let picture = display.get_image(format, window, 124, 0, WIDTH as u16, 300, !0);
    let Ok(picture) = picture.unwrap().reply() else {
        return Default::default();
    };
    let picture = picture.data;
    let color = |x: usize, y: usize| {
        // Blue, green, red and an unused byte.
        let pixel = &picture[(y * WIDTH + x) * 4..];
        [pixel[2], pixel[1], pixel[0]]
    };
    let page = color(WIDTH - 1, 299);
    let bar = (0..299).rfind(|y| color(WIDTH - 1, *y) != page);
    let lock = (50..70).flat_map(|y| (0..20).map(move |x| (x, y)));
    let lock = lock.map(|(x, y)| color(x, y)).collect();
    (page, bar.map_or(0, |row| row + 1), lock)
}

/// The lock is about the page that is shown, also after going back, and a click on it opens the
/// drawer.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_lock_shows_how_a_page_was_encrypted() {
    use rustls::crypto::aws_lc_rs::kx_group::{X25519, X25519MLKEM768};
    const GREEN: [u8; 3] = [0x1b, 0x6a, 0x43];
    const BLUE: [u8; 3] = [0x1f, 0x3b, 0x82];
    let post_quantum = serve_securely(X25519MLKEM768, "yellow", "about:blank");
    let classic = serve_securely(X25519, "lime", &post_quantum);
    let temporary = temporary_folder("lock");
    let certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/tls.crt");
    let mut command = Browser::command(&classic, &temporary);
    let mut browser = Browser::start(command.env("SSL_CERT_FILE", certificate));
    let _ = browser.crashes();
    // The server would start again whenever the last one leaves.
    let (display, root) = browser.1.connect();
    let look = || page_and_lock(&display, root, browser.0.id());
    // Never the lock of one page over the other one.
    let wait_for = |page: [u8; 3], lock: [u8; 3], other: [u8; 3]| {
        let start = Instant::now();
        loop {
            let (now, bar, mut colors) = look();
            colors.dedup();
            if now == page {
                assert!(!colors.contains(&other), "the wrong lock");
                if colors.contains(&lock) && bar == BAR as usize {
                    return;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{now:?} {bar} {colors:?}"
            );
        }
    };
    const YELLOW: [u8; 3] = [255, 255, 0];
    const MAGENTA: [u8; 3] = [255, 0, 255];
    wait_for(LIME, GREEN, BLUE);
    write(&browser, &[], "1");
    wait_for(YELLOW, BLUE, GREEN);
    // Clicks in the drawer and below it both close it, and only the second one is for the page.
    for (y, page) in [(BAR + 15, YELLOW), (400, MAGENTA)] {
        click(&browser, 134, 60);
        let start = Instant::now();
        while look().1 < BAR as usize + 30 {
            assert!(start.elapsed() < Duration::from_secs(60), "no drawer");
        }
        click(&browser, 500, y);
        wait_for(page, BLUE, GREEN);
    }
    // Back.
    click(&browser, 24, 60);
    wait_for(LIME, GREEN, BLUE);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
}

/// One frame is too busy to say that the mouse has left it, another one goes away under the mouse.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_tooltip_goes_when_the_mouse_is_not_over_its_page() {
    const HTML: &str = "Content-Type: text/html";
    let pages = &[
        (
            "/",
            HTML,
            r#"<style>
                body { margin: 0; }
                body > * { position: absolute; border: 0; width: 700px; height: 100px; }
            </style>
            <iframe src="FAR/busy"></iframe>
            <iframe id="going" src="FAR/going" style="top: 150px"></iframe>
            <div title="a tooltip" style="top: 300px"></div>
            <script>
                SAY
                onmessage = () => setTimeout(() => going.remove(), 3000);
                say("end");
            </script>"#,
        ),
        (
            "/going",
            HTML,
            r#"<div title="a tooltip" style="height: 90px"></div><script>
            onmousemove = () => {
                onmousemove = null;
                parent.postMessage("", "*");
            };
            </script>"#,
        ),
        (
            "/busy",
            HTML,
            r#"<div title="a tooltip" style="height: 90px"></div><script>
            onmousemove = () => {
                onmousemove = null;
                setTimeout(() => {
                    for (const end = Date.now() + 20000; Date.now() < end;);
                }, 500);
            };
            </script>"#,
        ),
    ];
    say_and_look("tooltip", pages, |browser| {
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        let wait_for = |has_tooltip: bool| {
            let start = Instant::now();
            loop {
                let format = ImageFormat::Z_PIXMAP;
                let picture = display.get_image(format, window, 200, BAR, 500, 450, !0);
                let picture = picture.unwrap().reply().unwrap().data;
                let is_white = |pixel: &[u8]| pixel[..3] == [255; 3];
                if picture.chunks(4).all(is_white) != has_tooltip {
                    return;
                }
                assert!(start.elapsed() < Duration::from_secs(8), "{has_tooltip}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let move_to = |x, y| {
            let input = display.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, x, y, 0);
            input.unwrap().check().unwrap();
        };
        wait_for(false);
        // The second place to go to is outside the window.
        for (from, to) in [(200, (300, 200)), (350, (1270, 350)), (50, (300, 120))] {
            move_to(300, BAR + from);
            wait_for(true);
            move_to(to.0, BAR + to.1);
            wait_for(false);
        }
    });
}

/// Looks at the window for this long. Returns each new pair of a site, as a picture of its name, and
/// the color of the page below it. White is left out, because nothing is drawn then.
#[cfg(target_os = "linux")]
fn sites_and_colors(browser: &Browser, time: Duration) -> Vec<(Vec<u8>, [u8; 3])> {
    let (display, root) = browser.1.connect();
    let window = window_of(&display, root, browser.0.id()).unwrap();
    let start = Instant::now();
    let mut seen = Vec::new();
    while start.elapsed() < time {
        let picture = display.get_image(ImageFormat::Z_PIXMAP, window, 205, 50, 110, 100, !0);
        let picture = picture.unwrap().reply().unwrap().data;
        let site = picture[..110 * 4 * 20].to_vec();
        // Blue, green, red and an unused byte.
        let color = picture[picture.len() - 4..][..3].try_into().unwrap();
        let pair = (site, color);
        if color != [255; 3] && seen.last() != Some(&pair) {
            seen.push(pair);
        }
    }
    seen
}

#[cfg(target_os = "linux")]
const LIME: [u8; 3] = [0, 255, 0];
#[cfg(target_os = "linux")]
const RED: [u8; 3] = [0, 0, 255];

/// What the bar says is about what is below it, at every moment. The other page comes late, and is
/// then busy before it has anything to show.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_address_changes_together_with_the_page() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<body style="background: lime"><script>SAY
            setTimeout(() => say("end"), 1000);
            onkeydown = () => {
                location = "FAR/slow";
                document.title = "FAR/slow";
                history.pushState("", "", "/#FAR/slow");
            };</script>"#,
        ),
        (
            "/slow",
            "Content-Type: text/html",
            r#"<body style="background: red"><script>
            for (const end = Date.now() + 1000; Date.now() < end;);</script>"#,
        ),
    ];
    let (_, seen) = say_and_look("tabs-address", pages, |browser| {
        write(browser, &[], "1");
        sites_and_colors(browser, Duration::from_secs(5))
    });
    let colors: Vec<_> = seen.iter().map(|(_, color)| *color).collect();
    assert_eq!(colors, [LIME, RED]);
    assert!(seen[0].0 != seen[1].0);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_address_changes_together_with_the_tab() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<title>NEAR/other first got ()</title><body style="background: lime">
            <script>SAY setTimeout(() => say("end"), 1000);</script>"#,
        ),
        (
            "/other",
            "Content-Type: text/html",
            r#"<title>other</title><body style="background: red">"#,
        ),
    ];
    let (_, seen) = say_and_look("tabs-change", pages, |browser| {
        let titles = Titles::new(browser);
        let address = other_address(&titles);
        write(browser, CONTROL, "t");
        write(browser, &[], &format!("{address}\n"));
        titles.wait_for(|title| title.contains("] other"));
        std::thread::sleep(Duration::from_secs(1));
        std::thread::scope(|scope| {
            let looks = scope.spawn(|| sites_and_colors(browser, Duration::from_secs(6)));
            for _ in 0..10 {
                write(browser, CONTROL, "1");
                std::thread::sleep(Duration::from_millis(200));
                write(browser, CONTROL, "2");
                std::thread::sleep(Duration::from_millis(200));
            }
            looks.join().unwrap()
        })
    });
    assert!(seen.len() > 10, "{}", seen.len());
    let site_of = |color| &seen.iter().find(|pair| pair.1 == color).unwrap().0;
    assert!(site_of(LIME) != site_of(RED));
    let right = seen.iter().filter(|(site, color)| site == site_of(*color));
    assert_eq!(right.count(), seen.len());
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_newest_address_opens_while_others_still_load() {
    let html = "Content-Type: text/html";
    let first = r#"<title>NEAR/other first got ()</title><script>SAY
        setTimeout(() => say("end"), 500);</script>"#;
    let always_leaves = r#"<title>leaves</title><script>
        let count = 0;
        onload = () => setInterval(() => { location = `/slow?${count++}`; }, 20);</script>"#;
    let pages = vec![
        ("/", html, first),
        ("/other", html, "<title>other</title>"),
        ("/leaves", html, always_leaves),
        ("/slowend", html, "<title>end</title>"),
        ("/nothing", html, ""),
    ];
    // Takes connections, and never answers.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent = format!(
        "http://127.0.0.1:{}/\n",
        silent.local_addr().unwrap().port()
    );
    say_and_look("tabs-newest", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let open = |address: &str, title: &str| {
            write(browser, CONTROL, "l");
            write(browser, &[], address);
            let seen = titles.wait_for(|seen| seen.contains(title));
            let is_there = seen.last().is_some_and(|seen| seen.contains(title));
            assert!(is_there, "{title}: {seen:?}");
        };
        let other = other_address(&titles);
        let near = |path| other.replace("/other", path) + "\n";
        // In a tab with a page, and in one without.
        for keys in ["", "t"] {
            for address in [&silent, &near("/nothing")] {
                write(browser, CONTROL, keys);
                write(browser, CONTROL, "l");
                write(browser, &[], address);
                std::thread::sleep(Duration::from_millis(500));
                open(&near("/other"), "] other");
                open(&near("/leaves"), "] leaves");
            }
        }
        open(&near("/slowend"), "] end");
    });
}

/// Each page copies the address of the other one in its own way, also right after the last copy.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn what_a_page_copies_can_be_pasted_into_the_bar() {
    let html = "Content-Type: text/html";
    let page = |name: &str, next: &str, last: &str| {
        format!(
            r#"<title>{name}</title><script>SAY
            oncopy = event => {{
                event.preventDefault();
                event.clipboardData.setData("text/plain", "NEAR{next}");
                event.clipboardData.setData("text/html", "<b>not this</b>");
            }};
            onload = () => say("{last}");</script>"#
        )
        .leak() as &str
    };
    let pages = vec![
        ("/", html, page("one", "/two", "end")),
        ("/one", html, page("one", "/two", "one")),
        ("/two", html, page("two", "/one", "two")),
    ];
    say_and_look("tabs-copies", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        for name in ["two", "one", "two"] {
            write(browser, CONTROL, "c");
            // The page does this in its own time.
            std::thread::sleep(Duration::from_millis(500));
            write(browser, CONTROL, "l");
            write(browser, CONTROL, "v");
            write(browser, &[], "\n");
            let seen = titles.wait_for(|seen| seen.contains(&format!("] {name}")));
            let is_there = seen
                .last()
                .is_some_and(|seen| seen.contains(&format!("] {name}")));
            assert!(is_there, "{name}: {seen:?}");
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// The bar must not wait forever for something that isn't a page, such as a file to download.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_loading_line_ends_if_there_is_nothing_to_show() {
    let html = "Content-Type: text/html";
    let first = r#"<title>NEAR/other first got ()</title><script>SAY
        onload = () => say("end");</script>"#;
    let pages = vec![
        ("/", html, first),
        ("/other", html, "<title>other</title>"),
        ("/nothingslow", html, ""),
    ];
    say_and_look("tabs-line", pages.leak(), |browser| {
        let address = other_address(&Titles::new(browser));
        wait_for_line(browser, false);
        write(browser, CONTROL, "l");
        let nothing = address.replace("/other", "/nothingslow");
        write(browser, &[], &format!("{nothing}\n"));
        wait_for_line(browser, true);
        wait_for_line(browser, false);
    });
}

/// The line starts at the left, and only gets to the right when a page is there.
#[cfg(target_os = "linux")]
fn wait_for_line(browser: &Browser, is_there: bool) {
    let (display, root) = browser.1.connect();
    let window = window_of(&display, root, browser.0.id()).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let [left, right] = [5, 700].map(|x| {
            let line = BAR - 2;
            let ink = display.get_image(ImageFormat::Z_PIXMAP, window, x, line, 1, 1, !0);
            ink.unwrap().reply().unwrap().data
        });
        if (left != right) == is_there {
            return;
        }
        assert!(Instant::now() < end, "{is_there}: {left:?} {right:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The page that someone leaves still waits for a picture.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_loading_line_ends_after_going_back() {
    let html = "Content-Type: text/html";
    let first = r#"<script>onload = () => setTimeout(() => {
            if (!sessionStorage.seen) {
                sessionStorage.seen = "yes";
                location = "FAR/picture";
            }
        }, 100);</script>"#;
    let picture = r#"<script>SAY
        say("only-once").then(() => document.body.append(
            Object.assign(new Image(), { src: "/only-once" })));
        setTimeout(() => say("end"), 1000);</script><body><img src="/slow">"#;
    let pages = vec![("/", html, first), ("/picture", html, picture)];
    say_and_look("line-after-back", pages.leak(), |browser| {
        wait_for_line(browser, true);
        write(browser, &[64], "←");
        wait_for_line(browser, false);
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_loading_line_ends_when_a_load_is_given_up() {
    let html = "Content-Type: text/html";
    let page = r#"<title>NEAR/slower first got ()</title><script>SAY
        onload = () => setTimeout(() => say("end"), 100);</script>"#;
    // F5 instead of the address that the person has typed.
    let pages = vec![("/", html, page), ("/slower", html, "")];
    say_and_look("line-after-f5", pages.leak(), |browser| {
        let address = other_address(&Titles::new(browser));
        wait_for_line(browser, false);
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{address}\n"));
        wait_for_line(browser, true);
        type_keys(browser, &[71]);
        wait_for_line(browser, false);
    });

    // Back to another place in the page instead of F5.
    let page = r#"<script>SAY
        onload = () => setTimeout(() => {
            history.pushState(null, "", "/slower");
            say("end");
        }, 100);</script>"#;
    let pages = vec![("/", html, page), ("/slower", html, "")];
    say_and_look("line-after-place", pages.leak(), |browser| {
        wait_for_line(browser, false);
        type_keys(browser, &[71]);
        wait_for_line(browser, true);
        write(browser, &[64], "←");
        wait_for_line(browser, false);
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn tabs_can_be_moved_and_pinned() {
    let html = "Content-Type: text/html";
    let first = r#"<title>one</title><a href="/two" target="_blank" style="position: fixed; inset: 0"></a>
        <script>SAY
        onload = () => setTimeout(() => say("end"), 100);</script>"#;
    let pages = vec![("/", html, first), ("/two", html, "<title>two</title>")];
    say_and_look("move-tabs", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let next = |end: &str| {
            let seen = titles.wait_for(|seen| seen.contains(end));
            let is_there = seen.last().is_some_and(|last| last.contains(end));
            assert!(is_there, "{end} isn't in {seen:?}");
        };
        next("] one");
        click(browser, 300, 300);
        next("] two");
        // To the first place. The first one now is the second, and the last.
        write(browser, &[37, 50], "⇞");
        write(browser, CONTROL, "2");
        next("] one");
        write(browser, CONTROL, "⇟");
        next("] two");

        // The fourth line of the second tab's menu pins it, so it's the first.
        click_with(browser, 3, 400, 20);
        std::thread::sleep(Duration::from_millis(500));
        click(browser, 300, BAR + 114);
        std::thread::sleep(Duration::from_millis(500));
        write(browser, CONTROL, "1");
        next("] one");
        // Nothing gets before it.
        write(browser, CONTROL, "2");
        next("] two");
        write(browser, &[37, 50], "⇞");
        write(browser, CONTROL, "1");
        next("] one");
    });
}

/// Whatever the page forbids, and without what did nothing in its markup before.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn an_article_can_be_read_without_the_rest() {
    let words = "<p>Many words, one after the other, make an article, and not a menu. ".repeat(30);
    let article = format!(
        r##"<title>article</title><style nonce="own">body {{ background: red }} p {{ color: red }}</style>
        <div id="menu"><a href="/">Menu</a></div>
        <article><h1>An article</h1>{words}
        <p><a id="link" href="javascript:document.title='bad'">Link</a>
        <img src="/none" onerror="document.title = 'bad'">
        <noscript><img src="/none" onerror="document.title = 'bad'"></noscript>{words}</article>
        <script nonce="own">SAY
        const state = () => {{
            const host = document.querySelector("rustybrowser-reading");
            return `${{host ? "reading" : "whole"}} ${{getComputedStyle(document.body).display}}`;
        }};
        addEventListener("keyup", event => {{
            if (event.key === "a") document.title = state();
        }});
        onload = () => say("end");</script>"##
    );
    let rules = "Content-Type: text/html\r\nContent-Security-Policy: default-src 'none'; \
        script-src 'nonce-own'; style-src 'nonce-own'; connect-src 'self'";
    let pages = vec![("/", rules, &*article.leak())];
    say_and_look("reading", pages.leak(), |browser| {
        const PAPER: [u8; 3] = [0xf7, 0xf7, 0xf6];
        let titles = Titles::new(browser);
        let next = |end: &str| {
            let seen = titles.wait_for(|seen| seen.contains(end));
            let is_there = seen.last().is_some_and(|last| last.contains(end));
            assert!(is_there, "{end} isn't in {seen:?}");
        };
        // Beside the text.
        let shows = |color: [u8; 3]| {
            let end = Instant::now() + Duration::from_secs(60);
            while color_at(browser, 3, 300) != color {
                let last = color_at(browser, 3, 300);
                assert!(Instant::now() < end, "it is still {last:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        next("] article");
        shows(RED);
        type_keys(browser, &[]);
        write(browser, &[], "⑨");
        shows(PAPER);
        write(browser, &[], "a");
        next("reading none");
        write(browser, &[], "⑨");
        shows(RED);
        write(browser, &[], "a");
        next("whole block");
        // The copy that was searched for the article doesn't count as another page on its way.
        std::thread::sleep(Duration::from_secs(1));
        assert_ne!(color_at(browser, 20, 83), [0x1a, 0x48, 0xb9]);
    });
}

/// It's a text in a tab of its own, in which nothing runs, also when it's loaded again.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_source_of_a_page_is_shown_as_text() {
    let pages = &[(
        "/",
        "Content-Type: text/html\r\nRefresh: 600; url=/other",
        r#"<!doctype html><title>made</title><body style="margin: 0; background: red"><script>SAY
        onload = () => say("end");</script>"#,
    )];
    say_and_look("source", pages, |browser| {
        const WHITE: [u8; 3] = [255; 3];
        let shows = |color: [u8; 3]| {
            let end = Instant::now() + Duration::from_secs(60);
            while color_at(browser, 3, 500) != color {
                let last = color_at(browser, 3, 500);
                assert!(Instant::now() < end, "it is still {last:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        shows(RED);
        type_keys(browser, &[]);
        write(browser, &[37], "u");
        shows(WHITE);
        // Some of the letters are dark.
        let end = Instant::now() + Duration::from_secs(60);
        while !(8..200).any(|x| (90..110).any(|y| color_at(browser, x, y)[0] < 100)) {
            assert!(Instant::now() < end, "there is no text");
        }
        // The same again, and not the page.
        write(browser, &[37], "r");
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            assert_ne!(color_at(browser, 3, 500), RED);
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// They have the same cookies, and each one draws its own page and gets its own keys. Tabs can move
/// between them, and a closed window comes back with all of its tabs.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn several_windows_work_side_by_side() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html\r\nSet-Cookie: is=shared",
            r#"<title>first</title><body style="margin: 0; background: red">
            <a href="/linked" style="display: block; height: 100vh"></a><script>SAY
            onload = () => say("end"); onkeydown = event => document.title += event.key;
            </script>"#,
        ),
        (
            "/linked",
            "Content-Type: text/html",
            r#"<body style="background: blue"><script>
            document.title = `linked ${document.cookie}`;
            onkeydown = event => document.title += event.key;</script>"#,
        ),
    ];
    say_and_look("windows", pages, |browser| {
        const BLUE: [u8; 3] = [255, 0, 0];
        const WAIT: Duration = Duration::from_millis(700);
        let (display, root) = browser.1.connect();
        let windows = || windows_of(&display, root, browser.0.id()).unwrap_or_default();
        let title = |window| title_in(&display, window).unwrap_or_default();
        let wait_until = |what: &str, is_it: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(60);
            while !is_it() {
                let titles: Vec<_> = windows().into_iter().map(title).collect();
                assert!(Instant::now() < end, "{what}: {titles:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
            std::thread::sleep(WAIT);
        };
        // A window manager would do that.
        let to_front = |window| {
            let above = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
            display
                .configure_window(window, &above)
                .unwrap()
                .check()
                .unwrap();
            give_keyboard_to(&display, window);
            std::thread::sleep(WAIT);
        };
        let shows = |window, expected: [u8; 3]| {
            let pixel = display.get_image(ImageFormat::Z_PIXMAP, window, 300, 300, 1, 1, !0);
            pixel.unwrap().reply().unwrap().data[..3] == expected
        };
        // The window that isn't one of these.
        let new = |known: &[u32]| {
            let is_there = || windows().len() == known.len() + 1;
            wait_until("no new window", &is_there);
            let window = windows()
                .into_iter()
                .find(|it| !known.contains(it))
                .unwrap();
            to_front(window);
            window
        };

        let first = window_of(&display, root, browser.0.id()).unwrap();
        wait_until("no first page", &|| title(first).contains("] first"));
        click_with(browser, 3, 300, 200);
        std::thread::sleep(WAIT);
        // The second line of the menu.
        click(browser, 340, 250);
        let second = new(&[first]);
        wait_until("no page from the link", &|| {
            title(second).contains("] linked is=shared")
        });
        wait_until("no picture of the second", &|| shows(second, BLUE));
        write_in_front(browser, &[], "a");
        wait_until("no key in the second", &|| {
            title(second).contains("shareda")
        });
        to_front(first);
        wait_until("no picture of the first", &|| shows(first, RED));
        write_in_front(browser, &[], "b");
        wait_until("no key in the first", &|| title(first).contains("firstb"));

        write_in_front(browser, CONTROL, "n");
        let third = new(&[first, second]);
        assert_eq!(title(third), "RustyBrowser");
        // Lists of one window are drawn right after another one.
        write_in_front(browser, &[CONTROL[0], SHIFT[0]], "a");
        std::thread::sleep(WAIT);
        write_in_front(browser, &[], "\x1b");
        write_in_front(browser, CONTROL, "l");
        write_in_front(browser, &[], "127.0.0.1:1\n");
        wait_until("no page in the empty one", &|| {
            title(third).contains("Error")
        });
        // It has marked the words that the person looks for.
        write_in_front(browser, CONTROL, "f");
        write_in_front(browser, &[], "e");
        std::thread::sleep(WAIT);
        close(&display, third);
        wait_until("the third one stays", &|| windows().len() == 2);

        // Without the first window, the others go on.
        to_front(first);
        close(&display, first);
        wait_until("the first one stays", &|| windows() == [second]);
        to_front(second);
        write_in_front(browser, &[], "c");
        wait_until("it stopped with the first one", &|| {
            title(second).contains("sharedac")
        });
        write_in_front(browser, &[CONTROL[0], SHIFT[0]], "t");
        let again = new(&[second]);
        wait_until("it didn't come back", &|| title(again).contains("] first"));
        wait_until("no picture after that", &|| shows(again, RED));

        write_in_front(browser, CONTROL, "t");
        write_in_front(browser, &[], "127.0.0.1:1\n");
        wait_until("no second tab", &|| title(again).contains("Error"));
        // The list of tabs has those of the other windows.
        to_front(second);
        write_in_front(browser, &[CONTROL[0], SHIFT[0]], "a");
        std::thread::sleep(WAIT);
        write_in_front(browser, &[], "first");
        std::thread::sleep(WAIT);
        write_in_front(browser, &[], "\n");
        wait_until("the other window's tab stays behind", &|| {
            title(again).contains("] first")
        });
        to_front(again);
        // The third line of its menu moves it.
        click_with(browser, 3, 400, 20);
        std::thread::sleep(WAIT);
        click(browser, 300, BAR + 84);
        let moved = new(&[second, again]);
        wait_until("no page there", &|| title(moved).contains("Error"));
        wait_until("it's still here", &|| title(again).contains("] first"));
    });
}

/// A new tab starts with an empty page if nothing else comes in time.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn nobody_goes_back_to_the_empty_page_of_a_new_tab() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<script>SAY
            document.title = `FAR/other first got () length: ${history.length}`; say("end");</script>"#,
        ),
        (
            "/other",
            "Content-Type: text/html",
            "<script>document.title = `length: ${history.length}`</script>",
        ),
    ];
    say_and_look("empty-start", pages, |browser| {
        let titles = Titles::new(browser);
        let other = other_address(&titles);
        write(browser, CONTROL, "t");
        write(browser, &[], "about:blank\n");
        rest(browser);
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{other}\n"));
        let seen = titles.wait_for(|title| title.contains("length: "));
        assert!(seen.last().unwrap().contains("length: 1"), "{seen:?}");
        // From then on, every page counts.
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{}\n", other.replace("/other", "/")));
        let seen = titles.wait_for(|title| title.contains("length: 2"));
        assert!(seen.last().unwrap().contains("length: 2"), "{seen:?}");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_tab_that_a_page_wrote_comes_back() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<title>FAR/other first got ()</title><body style="background: red"><script>SAY
            onclick = () => open().document.write("<title>written</title>");
            onload = () => say("end");</script>"#,
        ),
        ("/other", "Content-Type: text/html", "<title>typed</title>"),
    ];
    say_and_look("written-tab", pages, |browser| {
        let titles = Titles::new(browser);
        let other = other_address(&titles);
        wait_for_color(browser, RED);
        click(browser, 300, 300);
        let wait_for = |expected: &str| {
            let seen = titles.wait_for(|title| title.contains(expected));
            assert!(seen.last().unwrap().contains(expected), "{seen:?}");
            rest(browser);
        };
        wait_for("written");
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{other}\n"));
        wait_for("typed");
        write(browser, &[64], "←");
        wait_for("written");
    });
}

/// Also if the page puts a new box in the place of the one that was scrolled last.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn boxes_hear_that_the_mouse_scrolls_them() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>body { margin: 0; background: red }
        div { height: 200px; overflow: scroll } p { height: 9000px }</style><body><script>SAY
        let heard = [];
        const add = name => {
            const box = document.createElement("div");
            box.innerHTML = "<p>";
            box.onscroll = () => {
                if (heard.at(-1) !== name) heard.push(name);
                document.title = heard.join();
            };
            return box;
        };
        const first = add("first");
        document.body.append(first, add("second"));
        onclick = () => {
            first.replaceWith(add("new"));
            document.title = "replaced";
        };
        onload = () => say("end");</script>"#,
    )];
    say_and_look("scrolled-boxes", pages, |browser| {
        let titles = Titles::new(browser);
        rest(browser);
        let scroll = |y, expected: &str| {
            click_with(browser, 5, 300, y);
            let seen = titles.wait_for(|title| title.contains(expected));
            assert!(seen.last().unwrap().contains(expected), "{seen:?}");
        };
        scroll(BAR + 100, "first");
        scroll(BAR + 300, "first,second");
        scroll(BAR + 100, "first,second,first");
        click(browser, 300, BAR + 300);
        titles.wait_for(|title| title.contains("replaced"));
        rest(browser);
        scroll(BAR + 100, "first,second,first,new");
    });
}

/// The server never answers, so the tab has no page yet.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_window_comes_back_with_a_tab_that_still_loads() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        "<script>SAY say('end')</script>",
    )];
    let (port, server) = listen();
    let (sender, asked) = channel();
    handle_connections(server, move |mut connection| {
        let _ = sender.send(());
        // Until the browser gives up.
        let _ = connection.read_to_end(&mut Vec::new());
    });
    say_and_look("window-loads", pages, |browser| {
        let wait_for_request = |what: &str| {
            asked.recv_timeout(Duration::from_secs(60)).expect(what);
            rest(browser);
        };
        let (display, root) = browser.1.connect();
        let windows = || windows_of(&display, root, browser.0.id()).unwrap_or_default();
        let wait_for_windows = |count: usize| {
            let end = Instant::now() + Duration::from_secs(60);
            while windows().len() != count {
                assert!(Instant::now() < end, "{:?}", windows());
                std::thread::sleep(Duration::from_millis(50));
            }
            rest(browser);
        };
        let give_keyboard = |window: u32| {
            give_keyboard_to(&display, window);
            rest(browser);
        };
        let first = windows()[0];
        write(browser, CONTROL, "n");
        wait_for_windows(2);
        let second = windows().into_iter().find(|it| *it != first).unwrap();
        give_keyboard(second);
        write_in_front(browser, &[], &format!("127.0.0.1:{port}\n"));
        wait_for_request("nobody asked for the page");
        close(&display, second);
        wait_for_windows(1);
        give_keyboard(first);
        while asked.try_recv().is_ok() {}
        write_in_front(browser, &[CONTROL[0], SHIFT[0]], "t");
        wait_for_request("the tab didn't come back");
    });
}

/// A page of another website starts in the usual size.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_website_keeps_its_zoom() {
    const PAGE: &str = r#"<a href="FAR/far" style="position: fixed; inset: 0"></a><script>SAY
        const show = () => document.title = `first ${devicePixelRatio.toFixed(2)}`;
        show(); onresize = show; onload = () => say("end");</script>"#;
    const FAR: &str = r#"<script>
        const show = () => document.title = `far ${devicePixelRatio.toFixed(2)}`;
        show(); onresize = show;</script>"#;
    let pages = &[
        ("/", "Content-Type: text/html", PAGE),
        ("/far", "Content-Type: text/html", FAR),
    ];
    say_and_look("zoom", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |wanted: &str| {
            let seen = titles.wait_for(|title| title.contains(wanted));
            let is_there = seen.iter().any(|title| title.contains(wanted));
            assert!(is_there, "no {wanted} in {seen:?}");
            rest(browser);
        };
        type_keys(browser, &[]);
        next("first 1.00");
        write(browser, CONTROL, "-");
        next("first 0.90");
        click(browser, 300, 300);
        next("far 1.00");
        write(browser, CONTROL, "-");
        write(browser, CONTROL, "-");
        next("far 0.80");
        // Alt.
        write(browser, &[64], "←");
        next("first 0.90");
    });
}

/// The page gets its room with F11. At the top edge it comes back, also for a click without any other
/// move of the mouse.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_bar_leaves_the_full_screen_to_the_page() {
    const PAGE: &str = r#"<body style="margin: 0; height: 100vh"><script>SAY
        const name = location.pathname.slice(1) || "first";
        let last = 0;
        const show = () => document.title = `${name} ${innerHeight} ${last}`;
        show(); onresize = show; onload = () => say("end");
        onclick = event => {
            last = event.clientY;
            if (name == "first") open("/second"); else show();
        };</script>"#;
    let pages = &[
        ("/", "Content-Type: text/html", PAGE),
        ("/second", "Content-Type: text/html", PAGE),
    ];
    say_and_look("f11", pages, |browser| {
        let titles = Titles::new(browser);
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let size = display.get_geometry(window).unwrap().reply().unwrap();
        let next = |wanted: String| {
            let seen = titles.wait_for(|title| title.contains(&wanted));
            let is_there = seen.iter().any(|title| title.contains(&wanted));
            assert!(is_there, "no {wanted} in {seen:?}");
            rest(browser);
        };
        type_keys(browser, &[]);
        let small = size.height - 84;
        next(format!("first {small} 0"));
        click(browser, 300, 300);
        next(format!("second {small} 0"));
        type_keys(browser, &[95]);
        next(format!("second {} 0", size.height));
        click(browser, 300, 50);
        next(format!("second {} 50", size.height));
        let send = |event, detail| {
            let input = display.xtest_fake_input(event, detail, 0, root, 60, 0, 0);
            input.unwrap().check().unwrap();
        };
        send(MOTION_NOTIFY_EVENT, 0);
        rest(browser);
        send(BUTTON_PRESS_EVENT, 1);
        send(BUTTON_RELEASE_EVENT, 1);
        next(format!("first {} 216", size.height));
    });
}

/// The window closes while its box for a new bookmark is open.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_bookmark_keeps_the_name_that_was_just_typed() {
    const HTML: &str = "Content-Type: text/html";
    let pages = &[
        (
            "/",
            HTML,
            "<title>first</title><script>SAY say('end')</script>",
        ),
        ("/marked", HTML, "<title>marked</title>"),
    ];
    say_and_look("typed-name", pages, |browser| {
        let (display, root) = browser.1.connect();
        let windows = || windows_of(&display, root, browser.0.id()).unwrap_or_default();
        let title = |window| title_in(&display, window).unwrap_or_default();
        let wait_until = |what: &str, is_it: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(60);
            while !is_it() {
                assert!(Instant::now() < end, "{what}");
                std::thread::sleep(Duration::from_millis(50));
            }
            rest(browser);
        };
        let give_keyboard = |window: u32| {
            give_keyboard_to(&display, window);
            rest(browser);
        };
        let first = windows()[0];
        wait_until("no first page", &|| title(first).contains("] first"));
        let shown = title(first);
        let site = shown.split(['[', ']', ',']).nth(1).unwrap();
        write(browser, CONTROL, "n");
        wait_until("no second window", &|| windows().len() == 2);
        let second = windows().into_iter().find(|it| *it != first).unwrap();
        give_keyboard(second);
        write_in_front(browser, &[], &format!("http://{site}/marked\n"));
        wait_until("no page to mark", &|| title(second).contains("] marked"));
        write_in_front(browser, CONTROL, "d");
        rest(browser);
        // The title of the page is selected there.
        write_in_front(browser, &[], "zebra");
        rest(browser);
        close(&display, second);
        wait_until("the second window stays", &|| windows().len() == 1);

        give_keyboard(first);
        write_in_front(browser, &[CONTROL[0], SHIFT[0]], "o");
        rest(browser);
        write_in_front(browser, &[], "zebra");
        rest(browser);
        // The only page that is left opens.
        write_in_front(browser, &[], "\n");
        wait_until("no bookmark with that name", &|| {
            title(first).contains("] marked")
        });
    });
}

/// It gets nothing from the window that opened it, stays when that one closes, and writes nothing about
/// its pages on the disk, not even when it's stopped by force.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_private_window_knows_nothing_and_leaves_nothing() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<title>first</title><body style="margin: 0">
            <a href="/unusualname" style="display: block; height: 100vh">a</a><script>SAY
            document.cookie = "from=first; max-age=9999";
            localStorage.from = "first";
            onload = () => say("end");</script>"#,
        ),
        (
            "/unusualname",
            "Content-Type: text/html\r\nCache-Control: max-age=9999\r\n\
             Set-Cookie: is=unusualcookie; max-age=9999",
            r#"<script>
            const before = document.cookie + localStorage.length + document.referrer;
            localStorage.is = document.cookie;
            document.title = `second ${before}, ${localStorage.is}`;
            </script>"#,
        ),
    ];
    const SOON: Duration = Duration::from_secs(60);
    say_and_look("private", pages, |browser| {
        let (display, root) = browser.1.connect();
        let title = |process: &String| title_of_window(&display, root, process.parse().ok()?);
        let windows = || {
            let mut all = page_processes(browser);
            all.retain(|process| title(process).is_some());
            all
        };
        let wait_until = |what: &str, is_it: &dyn Fn() -> bool| {
            let end = Instant::now() + SOON;
            while !is_it() {
                assert!(Instant::now() < end, "{what}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };

        Titles::new(browser).wait_for(|title| title.contains("] first"));
        std::thread::sleep(Duration::from_secs(1));
        click_with(browser, 3, 300, 200);
        std::thread::sleep(Duration::from_secs(1));
        // The third line of the menu.
        click(browser, 340, 280);
        wait_until("no window from the link", &|| windows().len() == 1);
        let from_link = windows().remove(0);
        let is_loaded = || title(&from_link).is_some_and(|title| title.contains("second"));
        wait_until("no page in the window", &is_loaded);
        let seen = title(&from_link).unwrap();
        let expected = "] second is=unusualcookie0, is=unusualcookie - RustyBrowser (private)";
        assert!(seen.ends_with(expected), "{seen}");
        // Everyone on the computer can read this.
        let arguments = std::fs::read(format!("/proc/{from_link}/cmdline")).unwrap();
        assert!(arguments.ends_with(b"\0--private\0-\0"), "{arguments:?}");

        write(browser, &[37, 50], "n");
        wait_until("no window from the keys", &|| windows().len() == 2);
        let from_keys = windows().into_iter().find(|it| *it != from_link).unwrap();
        let is_private = || title(&from_keys).is_some_and(|title| title.ends_with("(private)"));
        wait_until("it isn't private", &is_private);

        close_window(browser);
        let is_closed = || title(&browser.0.id().to_string()).is_none();
        wait_until("the first window stays", &is_closed);
        std::thread::sleep(Duration::from_secs(1));
        for process in [&from_link, &from_keys] {
            assert!(title(process).is_some(), "it went with the first window");
        }
        assert!(!files_with(&browser.2, &["XDG_DOWNLOAD_DIR"]).is_empty());
        let written = || files_with(&browser.2, &["unusualname", "unusualcookie"]);
        assert_eq!(written(), Vec::<PathBuf>::new());
        assert!(send("-KILL", &from_link));
        wait_until("it's still there", &|| title(&from_link).is_none());
        assert_eq!(written(), Vec::<PathBuf>::new());
        send("-KILL", &from_keys);
    });
}

/// Many desktops keep what programs print. An ordinary window says which script is missing.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_private_window_prints_no_addresses() {
    const PAGE: &str = "data:text/html,<script src='http://unusualname.invalid/'></script>
        <script>onload = () => document.title = 'end'</script>";
    let printed = |name: &str, arguments: &[&str]| {
        let temporary = temporary_folder(name);
        let mut command = Browser::command(arguments[0], &temporary);
        command.args(&arguments[1..]).env_remove("RUST_LOG");
        let mut browser = Browser::start(&mut command);
        let titles = Titles::new(&browser).wait_for(|title| title.contains("] end"));
        let mut errors = browser.0.stderr.take().unwrap();
        drop(browser);
        let _ = std::fs::remove_dir_all(&temporary);
        assert!(titles.last().unwrap().contains("] end"), "{titles:?}");
        let mut printed = String::new();
        errors.read_to_string(&mut printed).unwrap();
        printed
    };
    assert!(printed("prints", &[PAGE]).contains("unusualname"));
    assert_eq!(printed("prints-nothing", &["--private", PAGE]), "");
}

/// Some never end, and others wait for somebody to write into them.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn only_ordinary_files_are_opened() {
    let temporary = temporary_folder("devices");
    let pipe = temporary.join("pipe");
    let made = Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let is_error = |title: &str| title.contains("Error loading");
    for file in [Path::new("/dev/zero"), &pipe] {
        let browser = Browser::open(file.to_str().unwrap(), &temporary);
        let titles = Titles::new(&browser).wait_for(is_error);
        assert!(is_error(titles.last().unwrap()), "{file:?} {titles:?}");
    }
    let _ = std::fs::remove_dir_all(&temporary);
}

/// The person exports them there first, and then chooses the file here.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn bookmarks_of_another_browser_can_be_opened() {
    use std::os::unix::fs::PermissionsExt;

    let (port, reports) = serve();
    let temporary = temporary_folder("import");
    let file = temporary.join("bookmarks.html");
    let link = format!(r#"<DT><A HREF="http://127.0.0.1:{port}/odd_title">Odd</A>"#);
    std::fs::write(&file, link).unwrap();
    // It opens the window for files where the desktop has none, and says what was chosen.
    let chooser = temporary.join("zenity");
    std::fs::write(&chooser, format!("#!/bin/sh\necho '{}'\n", file.display())).unwrap();
    std::fs::set_permissions(&chooser, PermissionsExt::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", temporary.display());
    let browser = Browser::start(Browser::command("about:blank", &temporary).env("PATH", path));
    let titles = Titles::new(&browser);
    titles.wait_for(|title| title.contains("RustyBrowser"));
    std::thread::sleep(Duration::from_secs(2));
    write(&browser, &[37, 50], "o");
    // Twice from the field to the link below it, the second time for the file.
    for keys in ["\t\n", "\t\n", "\n"] {
        std::thread::sleep(Duration::from_secs(1));
        write(&browser, &[], keys);
    }
    let opened = reports.recv_timeout(Duration::from_secs(60));
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert!(opened.is_ok(), "the bookmark didn't open");
}

/// The files in this folder with one of these words in them or in their names.
#[cfg(target_os = "linux")]
fn files_with(folder: &Path, words: &[&str]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for file in std::fs::read_dir(folder).unwrap() {
        let path = file.unwrap().path();
        if path.is_dir() {
            found.extend(files_with(&path, words));
        }
        let mut content = path.as_os_str().as_encoded_bytes().to_vec();
        if path.is_file() {
            content.extend(std::fs::read(&path).unwrap_or_default());
        }
        let has = |word: &&str| content.windows(word.len()).any(|it| it == word.as_bytes());
        if words.iter().any(has) {
            found.push(path);
        }
    }
    found
}

/// The icon of a page is there as long as the page, and comes back with it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_tab_shows_the_icon_of_its_page() {
    let html = "Content-Type: text/html";
    let first = r#"<link rel="icon" href="/red"><script>SAY
        onpageshow = () => setTimeout(() => say("end"), 100);</script>
        <iframe srcdoc="<link rel='icon' href='/blue'>"></iframe>
        <a href="/bare" style="position: fixed; inset: 0"></a>"#;
    let picture = "Content-Type: image/svg+xml";
    let red = r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
        <rect width="32" height="32" fill="red" /></svg>"#;
    let blue = r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32">
        <rect width="32" height="32" fill="blue" /></svg>"#;
    let pages = vec![
        ("/", html, first),
        ("/red", picture, red),
        ("/blue", picture, blue),
        ("/bare", html, "<title>bare</title>"),
    ];
    say_and_look("tab-icon", pages.leak(), |browser| {
        wait_for_icon(browser, true);
        // Below the frame.
        click(browser, 300, 400);
        wait_for_icon(browser, false);
        write(browser, &[64], "←");
        wait_for_icon(browser, true);
    });

    // Without a link, a website can have its icon in the place where all browsers look.
    let page = r#"<script>SAY
        onload = () => setTimeout(() => say("end"), 100);</script>"#;
    let pages = vec![("/", html, page), ("/favicon.ico", picture, red)];
    say_and_look("tab-icon-without-link", pages.leak(), |browser| {
        wait_for_icon(browser, true);
    });
}

/// Whether the only tab has a red icon, which is a square of 16 dots. There's never a blue one.
#[cfg(target_os = "linux")]
fn wait_for_icon(browser: &Browser, is_there: bool) {
    let (display, root) = browser.1.connect();
    let window = window_of(&display, root, browser.0.id()).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let strip = display.get_image(ImageFormat::Z_PIXMAP, window, 0, 0, 100, 38, !0);
        let strip = strip.unwrap().reply().unwrap().data;
        let dots = |color: [u8; 3]| strip.chunks(4).filter(|dot| dot[..3] == color).count();
        assert_eq!(dots([255, 0, 0]), 0);
        let red = dots([0, 0, 255]);
        if red == if is_there { 256 } else { 0 } {
            return;
        }
        assert!(Instant::now() < end, "{is_there}: {red}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the page area shows now, as blue, green and red.
#[cfg(target_os = "linux")]
fn color(browser: &Browser) -> [u8; 3] {
    color_at(browser, 300, 300)
}

#[cfg(target_os = "linux")]
fn color_at(browser: &Browser, x: i16, y: i16) -> [u8; 3] {
    let (display, root) = browser.1.connect();
    let window = window_of(&display, root, browser.0.id()).unwrap();
    let pixel = display.get_image(ImageFormat::Z_PIXMAP, window, x, y, 1, 1, !0);
    pixel.unwrap().reply().unwrap().data[..3]
        .try_into()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn wait_for_color(browser: &Browser, expected: [u8; 3]) {
    // Without a graphics card, a page full of effects can take a minute on a busy computer.
    let end = Instant::now() + Duration::from_secs(120);
    while color(browser) != expected {
        assert!(Instant::now() < end, "it is still {:?}", color(browser));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A page can draw on a canvas first, and only then put it where it can be seen.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_canvas_keeps_what_was_drawn_before_it_was_shown() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>body { margin: 0 }</style><script>SAY
        const canvas = Object.assign(document.createElement("canvas"), { width: 800, height: 600 });
        const context = canvas.getContext("2d");
        context.fillStyle = "blue";
        context.fillRect(0, 0, 800, 600);
        let passed = 0;
        const go = () => {
            if (++passed < 5) return requestAnimationFrame(go);
            document.body.append(canvas);
            say("end");
        };
        onload = go;</script>"#,
    )];
    say_and_look("canvas-later", pages, |browser| {
        wait_for_color(browser, [255, 0, 0]);
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn an_emptied_page_does_not_show_what_was_there() {
    let page = r#"<body style="background: red"><script>SAY
        onload = () => setTimeout(() => {
            document.open();
            setTimeout(() => say("end"), 1000);
        }, 500);</script>"#;
    let pages = Vec::from([("/", "Content-Type: text/html", page)]).leak();
    assert_ne!(say_and_look("emptied", pages, color).1, RED);
}

/// These animations wait in one place, and then in another. In between, only a few numbers go to the
/// part of the browser that draws.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn moving_boxes_are_drawn_where_they_are() {
    let page = r#"<style>
        body { margin: 0; background: lime }
        div { position: absolute; width: 200px; height: 400px; top: 100px; background: red }
        #moves { left: 600px; animation: move 60s }
        #fades { left: 0; animation: fade 60s }
        @keyframes move { 0%, 1% { transform: none } 2%, 100% { transform: translateX(-400px) } }
        @keyframes fade { 0%, 3% { opacity: 0.01 } 4%, 100% { opacity: 1 } }
        </style><div id="fades"></div><div id="moves"></div><script>SAY
        document.getElementById("moves").onmousedown = ({ target }) => target.remove();
        onload = () => setTimeout(() => say("end"), 500);</script>"#;
    let pages = Vec::from([("/", "Content-Type: text/html", page)]).leak();
    say_and_look("moving-boxes-drawn", pages, |browser| {
        wait_for_color(browser, RED);
        click(browser, 300, 300);
        wait_for_color(browser, LIME);
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(color_at(browser, 100, 300), RED);
    });
}

/// The circle is as wide as its box, which is twice as high.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn drawings_keep_their_proportions() {
    let page = r#"<body style="margin: 0; background: lime">
        <svg viewBox="0 0 24 24" style="display: block; width: 600px; height: 1200px">
            <circle cx="12" cy="12" r="12" fill="red" />
        </svg><script>SAY onload = () => setTimeout(() => say("end"), 1000);</script>"#;
    let round = [("/", "Content-Type: text/html", page)];
    let stretched = page.replace("viewBox", r#"preserveAspectRatio="none" viewBox"#);
    let stretched = [("/", "Content-Type: text/html", &*stretched.leak())];
    let round = Vec::from(round).leak();
    say_and_look("round", round, |browser| wait_for_color(browser, LIME));
    let stretched = Vec::from(stretched).leak();
    say_and_look("stretched", stretched, |browser| {
        wait_for_color(browser, RED)
    });
}

/// It asked for these steps before, and its server answers after that.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_does_not_come_back_by_itself() {
    let html = "Content-Type: text/html";
    // The browser doesn't keep this page, so it asks for it again.
    let first = r#"<title>first</title><body style="background: red"><script>
        onbeforeunload = () => {};
        onload = () => setTimeout(() => location = "/steps", 100);</script>"#;
    let steps = r#"<title>NEAR/other first got ()</title><script>SAY
        onload = () => setTimeout(() => say("end").then(() => {
            history.back();
            for (let i = 0; i < 9; i++) {
                history.forward();
                history.back();
            }
        }), 100);</script>"#;
    let other_page = r#"<title>other</title><body style="background: lime">"#;
    let pages = vec![
        ("/slower", html, first),
        ("/steps", html, steps),
        ("/other", html, other_page),
    ];
    // The person types another address.
    say_and_look("left-by-address", pages.leak(), |browser| {
        let address = other_address(&Titles::new(browser));
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{address}\n"));
        wait_for_color(browser, LIME);
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(color(browser), LIME, "the page came back");
    });

    // The page goes back to another one by itself, and wants to be shown again after that.
    let other = r#"<body style="background: lime"><script>
        onbeforeunload = () => {};
        onload = () => setTimeout(() => {
            if (!sessionStorage.seen) {
                sessionStorage.seen = "yes";
                location = "/slower";
            }
        }, 100);</script>"#;
    let back = r#"<body style="background: red"><script>SAY
        onbeforeunload = () => {};
        onload = () => setTimeout(() => say("end").then(() => {
            history.back();
            history.forward();
        }), 100);</script>"#;
    let pages = vec![("/", html, other), ("/slower", html, back)];
    say_and_look("left-by-itself", pages.leak(), |browser| {
        wait_for_color(browser, LIME);
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(color(browser), LIME, "the page came back");
    });

    // One of its steps still loads a frame when the person leaves, and it asks for more of them
    // while the address loads.
    let first = r#"<body style="background: red"><script>
        onbeforeunload = () => {};
        onload = () => setTimeout(() => location = "/steps", 100);</script>"#;
    let steps = r#"<title>NEAR/slower/other first got ()</title><script>SAY
        onmessage = () => {
            onmessage = null;
            say("end").then(() => setInterval(() => history.back(), 100));
        };</script><iframe src="/frame-slower"></iframe>"#;
    let frame = r#"<script>onbeforeunload = () => {};
        onload = () => setTimeout(() => location = "/frame-two", 100);</script>"#;
    let two = r#"<script>onload = () => parent.postMessage("", "*");</script>"#;
    let pages = vec![
        ("/slower", html, first),
        ("/steps", html, steps),
        ("/frame-slower", html, frame),
        ("/frame-two", html, two),
        ("/slower/other", html, other_page),
    ];
    say_and_look("left-in-a-step", pages.leak(), |browser| {
        let address = other_address(&Titles::new(browser));
        write(browser, CONTROL, "l");
        write(browser, &[], &format!("{address}\n"));
        wait_for_color(browser, LIME);
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(color(browser), LIME, "the page came back");
    });
}

/// Only a load that the person asked for keeps a page from choosing another one.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_can_go_elsewhere_after_a_step_back() {
    let html = "Content-Type: text/html";
    // It isn't kept, so the step has to load it again.
    let first = r#"<body style="background: red"><script>
        onbeforeunload = () => {};
        onload = () => setTimeout(() => location = "/undecided", 100);</script>"#;
    let undecided = r#"<script>SAY
        onload = () => setTimeout(() => {
            history.back();
            setTimeout(() => say("end").then(() => location = "/other"), 500);
        }, 100);</script>"#;
    let other = r#"<body style="background: lime">"#;
    let pages = vec![
        ("/slower", html, first),
        ("/undecided", html, undecided),
        ("/other", html, other),
    ];
    say_and_look("elsewhere", pages.leak(), |browser| {
        wait_for_color(browser, LIME);
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(color(browser), LIME, "the page came back");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_newest_choice_of_the_person_wins() {
    let html = "Content-Type: text/html";
    let slow = r#"<body style="background: red">"#;
    let other = r#"<body style="background: lime">"#;
    // The page only follows the click later in the second case.
    for (time, expected) in [(0, LIME), (2000, RED)] {
        let first = r#"<title>NEAR/other first got ()</title><script>SAY
            onclick = () => setTimeout(() => location = "/other", TIME);
            onload = () => setTimeout(() => say("end"), 500);</script>"#;
        let first = first.replace("TIME", &time.to_string()).leak();
        let pages = vec![
            ("/", html, &*first),
            ("/other", html, other),
            ("/slower", html, slow),
        ];
        say_and_look("newest-choice", pages.leak(), |browser| {
            let address = other_address(&Titles::new(browser)).replace("/other", "/slower");
            let write_address = || {
                write(browser, CONTROL, "l");
                write(browser, &[], &format!("{address}\n"));
            };
            if time == 0 {
                write_address();
                std::thread::sleep(Duration::from_millis(500));
                click(browser, 300, 300);
            } else {
                click(browser, 300, 300);
                write_address();
            }
            wait_for_color(browser, expected);
        });
    }
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_hidden_tab_does_not_empty_the_window() {
    let html = "Content-Type: text/html";
    let first = r#"<title>NEAR/other first got ()</title><body style="background: lime">
        <script>SAY onload = () => say("end");</script>"#;
    // These two take turns, without loading again.
    let other = r#"<title>other</title><body style="background: red"><script>
        onpageshow = ({ persisted }) => {
            if (persisted) history.forward();
            else setTimeout(() => location = "/next", 100);
        };</script>"#;
    let next = r#"<title>next</title><body style="background: red"><script>
        onpageshow = () => history.back();</script>"#;
    let pages = vec![
        ("/", html, first),
        ("/other", html, other),
        ("/next", html, next),
    ];
    say_and_look("hidden-tab", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let address = other_address(&titles);
        write(browser, CONTROL, "t");
        write(browser, &[], &format!("{address}\n"));
        titles.wait_for(|title| title.contains("next"));
        write(browser, CONTROL, "1");
        wait_for_color(browser, LIME);
        let empty = (0..100).filter(|_| {
            std::thread::sleep(Duration::from_millis(20));
            color(browser) != LIME
        });
        assert!(empty.count() < 5, "the window is empty");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_file_can_be_loaded_again_after_another_page() {
    let temporary = temporary_folder("reloaded-file");
    let file = temporary.join("file.html");
    let page = "<script>document.title = `file ${Date.now()} END`;</script>";
    std::fs::write(&file, page).unwrap();
    let (port, server) = listen();
    handle_connections(server, move |mut connection| {
        let mut line = String::new();
        let _ = BufReader::new(connection.try_clone().unwrap()).read_line(&mut line);
        let _ = write!(
            connection,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 20\r\n\
             Connection: close\r\n\r\n<title>other</title>"
        );
    });
    let browser = Browser::open(&format!("file://{}", file.display()), &temporary);
    let titles = Titles::new(&browser);
    let is_file = |title: &str| title.contains("file ") && title.contains(" END");
    let first = titles.wait_for(is_file).pop().unwrap();
    write(&browser, CONTROL, "l");
    write(&browser, &[], &format!("http://localhost:{port}/\n"));
    titles.wait_for(|title| title.contains("other"));
    write(&browser, &[64], "←");
    let back = titles.wait_for(is_file).pop().unwrap();
    assert_eq!(back, first, "the file was kept");
    type_keys(&browser, &[71]);
    let again = titles.wait_for(|title| is_file(title) && title != first);
    assert!(
        is_file(again.last().expect("nothing happened")),
        "{again:?}"
    );
    wait_for_line(&browser, false);
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_new_address_ends_a_step_back() {
    // The browser keeps 20 pages of the history, so it asks for the first one again.
    let page = r#"HTTP/1.1 200 OK
Content-Type: text/html
Connection: close

<!DOCTYPE html><title>NAME</title><script>
const count = Number(location.search.slice(1));
if (location.pathname !== "/") document.title += ` of ${history.length}`;
if (location.pathname === "/") onload = () => setTimeout(() => {
    if (count < 22) location = `/?${count + 1}`;
    else START.then(() => history.go(-22));
}, 100);</script>"#;
    // The first page never answers again, or has nothing to show once the person has typed an
    // address. In the last case the page only goes back then.
    let cases = [
        (false, "Promise.resolve()"),
        (true, "Promise.resolve()"),
        (true, "fetch('/when-typed')"),
    ];
    for (answers, start) in cases {
        let page = page.replace("START", start);
        let (port, server) = listen();
        let (sender, asked) = channel();
        // How often the first page was asked for, and whether the typed one was.
        let state = Arc::new((Mutex::new((0, false)), std::sync::Condvar::new()));
        handle_connections(server, move |mut connection| {
            let mut request = String::new();
            let mut reader = BufReader::new(connection.try_clone().unwrap());
            while reader.read_line(&mut request).unwrap_or(0) > 2 {}
            let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
            let (state, changed) = &*state;
            let mut now = state.lock().unwrap();
            now.0 += usize::from(path == "/");
            let is_back = path == "/" && now.0 > 1;
            if is_back || path == "/when-typed" {
                let _ = sender.send(());
                let typed = changed.wait_while(now, |now| !answers || !now.1);
                drop(typed);
                let _ = connection.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
                return;
            }
            now.1 |= path == "/typed";
            changed.notify_all();
            drop(now);
            if path == "/typed" {
                std::thread::sleep(Duration::from_secs(1));
            }
            let name = format!("page {}", path.trim_start_matches(['/', '?']));
            let _ = connection.write_all(page.replace("NAME", &name).as_bytes());
        });
        let temporary = temporary_folder("tabs-steps");
        let address = format!("http://127.0.0.1:{port}/");
        let browser = Browser::open(&address, &temporary);
        let titles = Titles::new(&browser);
        let expect = |title: &str| {
            let title = format!("] {title} -");
            let seen = titles.wait_for(|seen| seen.contains(&title));
            let is_there = seen.last().is_some_and(|seen| seen.contains(&title));
            assert!(is_there, "{answers}, {start}, {title}: {seen:?}");
        };
        asked.recv_timeout(Duration::from_secs(120)).unwrap();
        let open = |name: &str| {
            write(&browser, CONTROL, "l");
            write(&browser, &[], &format!("{address}{name}\n"));
        };
        open("typed");
        // The step doesn't count, because its page never came.
        expect("page typed of 24");
        click(&browser, 24, 60);
        expect("page 22");
        open("again");
        expect("page again of 24");
        drop(browser);
        let _ = std::fs::remove_dir_all(&temporary);
    }
}

/// The person may be typing a password there.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_does_not_take_the_keyboard_from_another_window() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<body style="height: 100vh"><script>SAY
            let keys = 0, asked = 0;
            const tell = () => document.title = `asked ${asked} keys ${keys} height ${innerHeight}`;
            onkeydown = () => { keys++; tell(); };
            onclick = () => {
                document.title = "clicked";
                for (const time of [1000, 3000]) setTimeout(() => {
                    asked++;
                    document.documentElement.requestFullscreen().catch(() => {});
                    setTimeout(tell, 500);
                }, time);
            };
            onload = () => { asked = 0; tell(); say("end"); };</script>"#,
    )];
    say_and_look("keyboard", pages, |browser| {
        let titles = Titles::new(browser);
        let seen = titles.wait_for(|title| title.contains("height"));
        let height = seen
            .last()
            .unwrap()
            .split("height ")
            .nth(1)
            .unwrap()
            .to_owned();
        type_keys(browser, &[]);
        click(browser, 300, 300);
        titles.wait_for(|title| title.contains("clicked"));
        let (display, window) = other_window(browser);
        let focus = display.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME);
        focus.unwrap().check().unwrap();
        let seen = titles.wait_for(|title| title.contains("asked 2"));
        assert!(
            seen.last()
                .unwrap()
                .contains(&format!("asked 2 keys 0 height {height}")),
            "{seen:?}"
        );
        let focus = display.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(focus.focus, window);
    });
}

/// Otherwise the person may not know that it's a page, or how to leave it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_note_about_the_whole_screen_is_above_all_others() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>
        html { background: #00f; overflow: hidden }
        select { position: fixed; inset: 0 0 auto; width: 100%; height: 4px; opacity: 0 }
        </style><select></select><script>SAY
        document.querySelector("select").append(...Array.from({ length: 12 }, () => new Option("x")));
        onclick = event => event.clientY > 100 && document.documentElement.requestFullscreen()
            .then(() => document.title = "large");
        onload = () => { document.title = "ready"; say("end"); };</script>"#,
    )];
    say_and_look("screen-note", pages, |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|title| title.contains("ready"));
        // This brings up a short note.
        type_keys(browser, &[]);
        press_with_control(browser, KEY_PLUS);
        click(browser, 300, 300);
        titles.wait_for(|title| title.contains("large"));
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let size = display.get_geometry(window).unwrap().reply().unwrap();
        let (width, height) = (size.width, size.height);
        let look = || {
            let format = ImageFormat::Z_PIXMAP;
            let picture = display.get_image(format, window, 0, 0, width, height, !0);
            picture.unwrap().reply().unwrap().data
        };
        // The dots of a row that aren't the page.
        let covered = |row: &[u8]| -> Vec<usize> {
            let dots = row.as_chunks::<4>().0.iter().enumerate();
            let others = dots.filter(|(_, dot)| dot[..3] != [255, 0, 0]);
            others.map(|(place, _)| place).collect()
        };
        let length = 4 * usize::from(width);
        let end = Instant::now() + Duration::from_secs(3);
        let (mut before, mut row, mut places);
        loop {
            before = look();
            let rows = before.chunks_exact(length).map(covered).enumerate();
            (row, places) = rows.max_by_key(|(_, dots)| dots.len()).unwrap();
            // It's there once it no longer moves.
            if (200..usize::from(width)).contains(&places.len()) && look() == before {
                break;
            }
            assert!(Instant::now() < end, "only {} dots wide", places.len());
            std::thread::sleep(Duration::from_millis(100));
        }
        click(browser, 300, 2);
        let below = length * 200..length * 201;
        while look()[below.clone()] == before[below.clone()] {
            assert!(Instant::now() < end, "the list never came");
            std::thread::sleep(Duration::from_millis(50));
        }
        // Its edges are round, so what is behind them can be seen.
        let inside = 4 * (places[0] + 20)..4 * (places[places.len() - 1] - 20);
        let of_note = |picture: &[u8]| picture[row * length..][inside.clone()].to_vec();
        assert_eq!(
            of_note(&look()),
            of_note(&before),
            "the list covers the note"
        );
    });
}

/// It isn't there once the window is small, and comes again if the window stays large.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_note_about_the_whole_screen_follows_the_window() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>html { background: #00f }</style><script>SAY
        let count = 0;
        onclick = () => document.fullscreenElement ? document.exitFullscreen()
            : document.documentElement.requestFullscreen();
        document.onfullscreenchange = () => { document.title = `changed ${++count}`; };
        onload = () => { document.title = "ready"; say("end"); };</script>"#,
    )];
    say_and_look("screen-note-end", pages, |browser| {
        let titles = Titles::new(browser);
        titles.wait_for(|title| title.contains("ready"));
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        // Below the bar, if that is there.
        let is_there = |top: usize| {
            let size = display.get_geometry(window).unwrap().reply().unwrap();
            let format = ImageFormat::Z_PIXMAP;
            let (width, height) = (size.width, size.height);
            let picture = display.get_image(format, window, 0, 0, width, height, !0);
            let picture = picture.unwrap().reply().unwrap().data;
            let rows = picture.chunks_exact(4 * usize::from(width));
            rows.skip(top).any(|row| {
                let dots = row.as_chunks::<4>().0.iter();
                dots.filter(|dot| dot[..3] != [255, 0, 0]).count() > 200
            })
        };
        let wait_until = |top: usize, is_wanted: bool| {
            let end = Instant::now() + Duration::from_secs(3);
            while is_there(top) != is_wanted {
                assert!(
                    Instant::now() < end,
                    "the note should be there: {is_wanted}"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let change = |count: usize| {
            click(browser, 300, 300);
            titles.wait_for(|title| title.contains(&format!("changed {count}")));
            rest(browser);
        };
        type_keys(browser, &[]);
        change(1);
        wait_until(0, true);
        change(2);
        wait_until(84, false);
        std::thread::sleep(Duration::from_millis(500));
        assert!(!is_there(84));

        // F11, and its note goes.
        type_keys(browser, &[95]);
        wait_until(0, true);
        std::thread::sleep(Duration::from_secs(5));
        wait_until(0, false);
        change(3);
        change(4);
        wait_until(0, true);
    });
}

/// The title says who asks.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_note_does_not_cover_a_question() {
    const KEY_ENTER: u8 = 36;
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<style>html { background: #00f }</style><script>SAY
        onclick = () => alert("a");
        onload = () => { document.title = "ready"; say("end"); };</script>"#,
    )];
    say_and_look("note-question", pages, |browser| {
        Titles::new(browser).wait_for(|title| title.contains("ready"));
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let size = display.get_geometry(window).unwrap().reply().unwrap();
        // The bar has 84 rows. A note and the title are in the next 40, the rest of a question is below.
        let look = |from: i16, rows: u16| {
            let (format, left) = (ImageFormat::Z_PIXMAP, size.width as i16 / 2 - 100);
            let picture = display.get_image(format, window, left, from, 200, rows, !0);
            picture.unwrap().reply().unwrap().data
        };
        let (title, rest) = (|| look(90, 34), || look(140, 20));
        let wait_for = |is_there: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(5);
            while !is_there() {
                assert!(Instant::now() < end, "it never came");
                std::thread::sleep(Duration::from_millis(30));
            }
        };
        let is_page = || {
            rest()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|dot| dot[..3] == [255, 0, 0])
        };
        wait_for(&is_page);
        type_keys(browser, &[]);
        click(browser, 300, 300);
        wait_for(&|| !is_page());
        // It moves a little when it comes, and can't be answered at once.
        std::thread::sleep(Duration::from_secs(1));
        let (its_title, its_rest) = (title(), rest());
        type_keys(browser, &[KEY_ENTER]);
        wait_for(&is_page);
        press_with_control(browser, KEY_PLUS);
        click(browser, 300, 300);
        wait_for(&|| rest() == its_rest);
        assert!(title() == its_title, "the note covers the title");
    });
}

/// It could look like the whole browser, with any address in it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_next_page_does_not_keep_the_whole_screen() {
    let html = "Content-Type: text/html";
    let first = r#"<title>first</title><body style="height: 100vh"><script>SAY
        document.title = `small ${innerHeight}`;
        onclick = () => document.documentElement.requestFullscreen();
        onresize = () => {
            document.title = `large ${innerHeight}`;
            setTimeout(() => location = "FAR/other", 500);
        };
        say("end");</script>"#;
    let other = "<script>const tell = () => document.title = `other ${innerHeight}`;
        onresize = tell; tell();</script>";
    let pages = vec![("/", html, first), ("/other", html, other)];
    say_and_look("screen-next", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let height = |name: &str| {
            let seen = titles.wait_for(|title| title.contains(name));
            let title = seen.last().expect("no title");
            let number = title.split(name).nth(1);
            let number = number.and_then(|rest| rest.split(' ').next()?.parse::<u32>().ok());
            number.unwrap_or_else(|| panic!("no {name}: {seen:?}"))
        };
        let small = height("small ");
        // The window needs the keyboard.
        type_keys(browser, &[]);
        click(browser, 300, 300);
        assert!(height("large ") > small);
        let other = titles.wait_for(|title| title.contains(&format!("other {small}")));
        let last = other.last().expect("no other page");
        assert!(last.contains(&format!("other {small}")), "{other:?}");
    });
}

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_that_closes_itself_leaves_an_empty_tab() {
    let html = "Content-Type: text/html";
    let first = r#"<title>NEAR/other first got ()</title><script>SAY
        say("end"); setTimeout(close, 3000);</script>"#;
    let pages = vec![("/", html, first), ("/other", html, "<title>other</title>")];
    say_and_look("tabs-closes", pages.leak(), |browser| {
        let titles = Titles::new(browser);
        let address = other_address(&titles);
        let seen = titles.wait_for(|title| title == "RustyBrowser");
        assert!(seen.last().is_some_and(|title| title == "RustyBrowser"));
        write(browser, &[], &format!("{address}\n"));
        let seen = titles.wait_for(|title| title.contains("] other"));
        assert!(seen.last().is_some_and(|title| title.contains("] other")));
    });
}

/// Holds these files over places of the screen, one after the other, as a file manager does. It lets
/// go of them at the last one, or leaves the window from there.
#[cfg(target_os = "linux")]
fn drag_files(browser: &Browser, files: &[&Path], places: &[(i16, i16)], drops: bool) {
    let (display, source) = other_window(browser);
    let (_, root) = browser.1.connect();
    let window = window_of(&display, root, browser.0.id()).unwrap();
    let named = |name: &str| atom(&display, name.as_bytes()).unwrap();
    let selection = named("XdndSelection");
    let owner = display.set_selection_owner(source, selection, x11rb::CURRENT_TIME);
    owner.unwrap().check().unwrap();
    let list: String = (files.iter())
        .map(|file| format!("file://{}\r\n", file.display()))
        .collect();
    let tell = |name: &str, data: [u32; 4]| {
        let data = [source, data[0], data[1], data[2], data[3]];
        let message = ClientMessageEvent::new(32, window, named(name), data);
        let sent = display.send_event(false, window, EventMask::NO_EVENT, message);
        sent.unwrap().check().unwrap();
    };
    tell("XdndEnter", [5 << 24, named("text/uri-list"), 0, 0]);
    for (x, y) in places {
        let input = display.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, *x, *y, 0);
        input.unwrap().check().unwrap();
        let place = (*x as u32) << 16 | *y as u32;
        tell("XdndPosition", [0, place, 0, named("XdndActionCopy")]);
        let end = Instant::now() + Duration::from_millis(700);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            let Some(Event::SelectionRequest(asked)) = display.poll_for_event().unwrap() else {
                continue;
            };
            let (to, property, kind) = (asked.requestor, asked.property, asked.target);
            let list = list.as_bytes();
            let list = display.change_property8(PropMode::REPLACE, to, property, kind, list);
            list.unwrap().check().unwrap();
            let answer = SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: asked.time,
                requestor: to,
                selection: asked.selection,
                target: kind,
                property,
            };
            let sent = display.send_event(false, to, EventMask::NO_EVENT, answer);
            sent.unwrap().check().unwrap();
        }
    }
    tell(if drops { "XdndDrop" } else { "XdndLeave" }, [0; 4]);
    // The window still has to hear of it.
    std::thread::sleep(Duration::from_millis(200));
}

/// Otherwise the page would get what the person types there, or their next click.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_cannot_close_the_lists_of_the_browser() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>* { margin: 0 } html { background: red } iframe { position: fixed; bottom: 0 }</style>
            <iframe src="FAR/frame"></iframe><script src="/moves"></script><script>SAY
            let heard = "";
            onkeydown = event => { heard += event.key; };
            setInterval(() => { document.title = `heard ${heard};`; }, 50);
            onload = () => say("end");</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<script src="/moves"></script>"#,
        ),
        (
            "/moves",
            "Content-Type: text/javascript",
            "let number = 0;
            setInterval(() => {
                number += 1;
                if (number % 3 == 0) location.hash = number;
                else if (number % 3 == 1) history.pushState(number, '');
                else history.back();
            }, 150);",
        ),
    ];
    say_and_look("own-lists", pages, |browser| {
        let titles = Titles::new(browser);
        wait_for_color(browser, RED);
        type_keys(browser, &[]);
        let pause = || rest(browser);
        write(browser, CONTROL, "h");
        pause();
        for letter in ["a", "b", "c", "d"] {
            write(browser, &[], letter);
            std::thread::sleep(Duration::from_millis(300));
        }
        write(browser, &[], "\x1b");
        pause();
        write(browser, &[], "z");
        let seen = titles.wait_for(|title| title.ends_with("z; - RustyBrowser"));
        let last = seen.last().unwrap();
        // The page hears of the shortcut before the browser does.
        assert!(last.contains("heard Controlhz;"), "{seen:?}");
    });
}

/// A page can take its time before it wants a menu, and the mouse is over another one by then.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_late_menu_is_where_the_person_pressed() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<style>* { margin: 0 } html { background: red } iframe { border: 0; width: 300px; height: 300px }</style>
            <iframe src="FAR/frame"></iframe><script>SAY onload = () => say("end");</script>"#,
        ),
        (
            "/frame",
            "Content-Type: text/html",
            r#"<style>html { background: blue }</style><script>
            oncontextmenu = () => { const end = Date.now() + 1500; while (Date.now() < end); };
            </script>"#,
        ),
    ];
    say_and_look("late-menu", pages, |browser| {
        const BLUE: [u8; 3] = [255, 0, 0];
        let end = Instant::now() + Duration::from_secs(60);
        while color_at(browser, 120, 84 + 120) != BLUE {
            assert!(Instant::now() < end, "the frame never came");
            std::thread::sleep(Duration::from_millis(50));
        }
        type_keys(browser, &[]);
        click_with(browser, 3, 100, 84 + 100);
        let (display, root) = browser.1.connect();
        let moved = display.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, 500, 84 + 100, 0);
        moved.unwrap().check().unwrap();
        while color_at(browser, 120, 84 + 120) == BLUE {
            assert!(Instant::now() < end, "the menu never came there");
            assert_eq!(color_at(browser, 520, 84 + 120), RED);
            std::thread::sleep(Duration::from_millis(50));
        }
    });
}

/// The words that the person looks for are found as they're shown, the page moves to them, also in
/// boxes that scroll, and the page can't find out what they are.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn words_can_be_found_in_a_page() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title>
        <style>body { margin: 0 } .far { height: 3000px } #box { height: 100px; overflow: auto }</style>
        <p>One <b>wo</b>rd,   and the wo<p>rd that isn't in it.</p><p style="text-transform: uppercase">word</p>
        <p style="display: none">word</p><p style="visibility: hidden">word</p>
        <div id="box"><div class="far"></div>word</div>
        <div class="far"></div><p id="last">It’s the last WORD, an end</p><div class="far"></div>
        <script>SAY
        let number = 0;
        const show = text => { document.title = `${++number}: ${text}`; };
        Array.prototype.toJSON = String.prototype.toJSON = () => show("caught");
        const calls = [];
        for (const name in document) if (/find/i.test(name)) calls.push(name);
        const listen = () => {
            onscroll = () => show(`moved ${last.getBoundingClientRect().top < innerHeight}`);
            box.onscroll = () => show("box");
        };
        onresize = () => show(`size ${innerHeight}`);
        onkeydown = event => {
            if (event.key == "f" && event.ctrlKey) show("asked");
            if (event.key.length == 1 && !event.ctrlKey) show(`heard ${event.key}`);
        };
        onload = () => setTimeout(() => { listen(); say(`calls_${calls}`); say("end"); }, 500);
        </script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    let (said, ()) = say_and_look("found-words", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |part: &str| {
            let seen = titles.wait_for(|title| title.contains(part));
            let last = seen.last().filter(|title| title.contains(part));
            last.unwrap_or_else(|| panic!("no {part} in {seen:?}"));
        };
        type_keys(browser, &[]);
        write(browser, CONTROL, "f");
        next("size");
        write(browser, &[], "word\n\n");
        next("box");
        write(browser, &[], "\n");
        next("moved true");
        // Around to the first one, and back.
        write(browser, &[], "\n");
        next("moved false");
        write(browser, SHIFT, "\n");
        next("moved true");
        write(browser, &[], "\x1b");
        next("size");
        // Only the first place goes on like this, across two elements and several spaces.
        write(browser, CONTROL, "f");
        next("size");
        write(browser, &[], "word, and");
        next("moved false");
        write(browser, &[], "\x1b");
        next("size");
        // Only the last place has this, with another apostrophe.
        write(browser, CONTROL, "f");
        next("size");
        write(browser, &[], "it's");
        next("moved true");
        write(browser, &[], "\x1b");
        next("size");
        write(browser, &[], "x");
        next("heard x");
    });
    assert_eq!(said, ["calls_"]);
}

/// Words that are written wrong get a line in red while the person writes, and the menu corrects them
/// as if they had done it. The page only hears of the correction.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn wrong_words_are_underlined_and_corrected() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><style>
        body { margin: 0; background: white }
        body > * { box-sizing: border-box; display: block; width: 600px; height: 100px; margin: 0;
            border: 0; padding: 0; outline: 0; font: 20px/40px sans-serif; caret-color: black }
        </style><textarea></textarea><div contenteditable></div><textarea spellcheck="false"></textarea>
        <input value="teh old cat" readonly>
        <div contenteditable><code spellcheck="false">blorfi</code> <i contenteditable="false">blorfe</i>
            te</div>
        <script>SAY
        let number = 0;
        for (const type of ["beforeinput", "input"]) addEventListener(type, event => {
            if (event.data?.length == 1) return;
            const { value = event.target.innerText } = event.target;
            document.title = `${++number}: ${type} ${event.inputType} ${event.data} in ${value}`;
        });
        const [area, edited, plain] = document.body.children;
        addEventListener("keydown", event => {
            if (event.key == "Insert") {
                edited.style.color = "navy";
                setTimeout(() => { document.title = `${++number}: styled`; }, 300);
            }
            if (event.key == "F2") setTimeout(() => { area.value = "teh cat"; say("set"); }, 300);
        });
        say(`checks_${area.spellcheck}_${plain.spellcheck}`);
        onload = () => setTimeout(() => say("end"), 500);
        </script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    let (said, ()) = say_and_look("spelling", pages, |browser| {
        const DOWN: u8 = 116;
        const ENTER: u8 = 36;
        const F2: u8 = 68;
        const INSERT: u8 = 118;
        /// Whether something in this field is red, which nothing else there is.
        fn has_line(browser: &Browser, field: i16) -> bool {
            let (display, root) = browser.1.connect();
            let window = window_of(&display, root, browser.0.id()).unwrap();
            let top = 84 + 100 * field;
            let picture = display.get_image(ImageFormat::Z_PIXMAP, window, 0, top, 600, 100, !0);
            let picture = picture.unwrap().reply().unwrap().data;
            let is_red = |color: &[u8]| color[2] > 200 && color[0] < 80 && color[1] < 80;
            picture.chunks(4).any(is_red)
        }
        let wait_for_line = |field, is_there| {
            let end = Instant::now() + Duration::from_secs(20);
            while has_line(browser, field) != is_there {
                assert!(Instant::now() < end, "field {field} should be {is_there}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let rests = || std::thread::sleep(Duration::from_millis(700));
        let titles = Titles::new(browser);
        let next = |part: &str| {
            let seen = titles.wait_for(|title| title.contains(part));
            let is_there = seen.last().is_some_and(|title| title.contains(part));
            assert!(is_there, "no {part} in {seen:?}");
        };
        let go_to = |field: i16| click_with(browser, 1, 500, 84 + 100 * field + 20);
        let menu_at_start = |field: i16| {
            click_with(browser, 3, 10, 84 + 100 * field + 20);
            rests();
        };

        type_keys(browser, &[]);
        go_to(0);
        // It may still become another word.
        write(browser, &[], "teh");
        rests();
        assert!(!has_line(browser, 0));
        write(browser, &[], " cat");
        wait_for_line(0, true);
        menu_at_start(0);
        type_keys(browser, &[DOWN, ENTER]);
        next("input insertReplacementText the in the cat");
        wait_for_line(0, false);

        go_to(1);
        write(browser, &[], "teh blorfo cat");
        wait_for_line(1, true);
        menu_at_start(1);
        type_keys(browser, &[DOWN, ENTER]);
        next("input insertReplacementText the in the blorfo cat");
        rests();
        assert!(has_line(browser, 1));
        // Only an attribute changes.
        type_keys(browser, &[INSERT]);
        next("styled");
        rests();
        assert!(has_line(browser, 1));
        click_with(browser, 3, 60, 84 + 120);
        rests();
        write(browser, &[], "add");
        type_keys(browser, &[ENTER]);
        wait_for_line(1, false);

        go_to(2);
        write(browser, &[], "teh cat");
        go_to(3);
        rests();
        assert!(!has_line(browser, 2) && !has_line(browser, 3));
        // Parts that shouldn't be checked, and a word that is still written behind spaces that
        // aren't shown.
        go_to(4);
        rests();
        assert!(!has_line(browser, 4));
        write(browser, &[], "h");
        rests();
        assert!(!has_line(browser, 4));
        write(browser, &[], " cat");
        wait_for_line(4, true);
        // The word from before is right everywhere.
        go_to(0);
        write(browser, &[], " blorfo is");
        rests();
        assert!(!has_line(browser, 0));
        write(browser, &[], " blorfu is");
        wait_for_line(0, true);
        // What the page writes itself is only checked once the person goes on.
        type_keys(browser, &[F2]);
        wait_for_line(0, false);
        rests();
        assert!(!has_line(browser, 0));
        go_to(0);
        wait_for_line(0, true);
    });
    assert_eq!(said, ["checks_true_false"]);
}

/// What gets copied and pasted keeps links, lists and bold letters, and nothing that could run.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn copied_text_keeps_its_formatting() {
    const PAGE: &str = r##"<!DOCTYPE html><title>page</title><style>
        body { margin: 0; background: white } .strong { font-weight: 700 } .gone { display: none }
        pre, .lines { white-space: pre-wrap } .alone { user-select: none }
        main { height: 100px; overflow: hidden } #host { height: 100px }
        </style><main></main><div contenteditable id="host"></div><textarea></textarea>
        <script>SAY
        const [main, host, field] = ["main", "#host", "textarea"].map(it => document.querySelector(it));
        // The marks are where the selection begins and ends.
        const select = (root, html) => {
            root.innerHTML = html;
            const texts = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
            const ends = [];
            while (texts.nextNode()) for (const sign of ["~", "|"]) {
                const at = texts.currentNode.data.indexOf(sign);
                if (at < 0) continue;
                texts.currentNode.deleteData(at, 1);
                ends.push(texts.currentNode, at);
            }
            getSelection().setBaseAndExtent(...ends, ...(ends.length == 2 ? ends : []));
        };
        const plain = html => html.replaceAll("&nbsp;", "_").replace(/ style=""/g, "");
        const wrong = [];
        // How a command of the page puts it there.
        const insert = () => {
            const list = "<ul><li>1</li><li>2</li></ul>";
            for (const [expected, html, pasted] of [
                ["<p>a<b>x</b>b</p>", "<p>a|b</p>", "<b>x</b>"],
                ["<p>axb</p>", "<p>a|b</p>", "<p>x</p>"],
                ["<p>ax</p><p>yb</p>", "<p>a|b</p>", "<p>x</p><p>y</p>"],
                ["<p>ax</p><h1>y</h1><p>zb</p>", "<p>a|b</p>", "<p>x</p><h1>y</h1><p>z</p>"],
                [`<p>a</p>${list}<p>b</p>`, "<p>a|b</p>", list],
                [`<p>a</p>${list}`, "<p>a</p><p>|<br></p>", list],
                [`${list}<p>b</p>`, "<p>|b</p>", list],
                ["<p>a<b>b</b></p><p>x<b>c</b></p>", "<p>a<b>b|c</b></p>", "<p></p><p>x</p>"],
                ["<ul><li>a1</li><li>2b</li></ul>", "<ul><li>a|b</li></ul>", list],
                ["<ul><li>ax</li><li>yb</li></ul>", "<ul><li>a|b</li></ul>", "<p>x</p><p>y</p>"],
                ["<ul><li>a1</li><ul><li>2</li></ul><li>b</li></ul>", "<ul><li>a|b</li></ul>",
                    "<ul><li>1</li><ul><li>2</li></ul></ul>"],
                ["<ul><li>a1</li><li>2b</li></ul>", "<ul><li>a|b</li></ul>", "<ul>1<li>2</li></ul>"],
                ["<div>ax</div><div>yb</div>", "a|b", "<p>x</p><p>y</p>"],
                ["<div>one</div><div>ax</div><p>y</p><div>two</div>",
                    "<div>one</div>a|<div>two</div>", "<p>x</p><p>y</p>"],
                ["<p>x_y</p>", "<p>~old|</p>", "x&nbsp;y"],
                ["<table><tbody><tr><td><div>ax</div><div>yb</div></td></tr></tbody></table>",
                    "<table><tbody><tr><td>a|b</td></tr></tbody></table>", "<p>x</p><p>y</p>"],
                // What can be seen without any text stays.
                ["<p><svg><path></path></svg>x</p>", "<p><svg><path></path></svg>|</p>", "x"],
                ["<table><tbody><tr><td></td></tr></tbody></table>x",
                    "<table><tbody><tr><td></td></tr></tbody></table>|", "x"],
                // The caret doesn't go into these.
                [`<p>a<i contenteditable="false">x</i>b</p>`, "<p>a|b</p>", `<i contenteditable="false">x</i>`],
                ["<p>a</p><hr><p>b</p>", "<p>a|b</p>", "<hr>"],
                ["<p>a</p><table><tbody><tr><td>x</td></tr></tbody></table><p>b</p>", "<p>a|b</p>",
                    "<table><tr><td>x</td></tr></table>"],
                // It takes itself away again.
                ["<p>ab</p>", "<p>a|b</p>", `<iframe onload="this.remove()"></iframe>`],
                ["<p>acb</p>", "<p>a|b</p>", `<iframe onload="this.remove()"></iframe>c`],
                ["<p>a</p><div><table></table></div><p>b</p>", "<p>a|b</p>", "<div><table></table></div>"],
                ["<p>ay</p><p>b</p>", "<p>a|b</p>", `<p><iframe onload="this.remove()"></iframe>y</p><p></p>`],
            ]) {
                select(host, html);
                document.execCommand("insertHTML", false, pasted);
                document.execCommand("insertText", false, "^");
                const is = plain(host.innerHTML);
                if (is.replace("^", "") != expected || !is.includes("^")) wrong.push(`${pasted} in ${html}: ${is}`);
            }
        };
        // What the keys copy, and then paste.
        const cases = [
            [`one <b>two</b> <a href="https://a.test/">three</a>`,
                `~one <span class="strong">two</span> <a href="https://a.test" onclick="x">three</a>|`],
            [`<h2>A</h2><ul><li>b</li><li><i>c</i></li></ul>`,
                `<h2 id="x">~A</h2><script>1<\/script><ul>\n <li>b</li>\n <li><em style="color:red">c|</em></li></ul>`],
            [`<table><tbody><tr><td>1</td><td></td><td>2</td></tr></tbody></table><div><br></div>`,
                `<table><tbody><tr><td>~1</td><td></td><td>2|</td></tr></tbody></table>`],
            [`a<br>__b`, `<div class="lines">~a\n  b|</div>`],
            [`shown`, `~sh<i class="gone">hidden</i><img class="alone" src="https://a.test/b.png">own|`],
            [`<a href="https://a.test/">in</a>`, `<a href="https://a.test/">l~in|k</a>`],
        ];
        // What other programs could have put there.
        const hostile = `<!--StartFragment--><p onclick="ran()" style="color:red;font-weight:bold">x`
            + `<img src="nothing" onerror="ran()"><img src="https://127.0.0.1:1/a.png" onload="ran()">`
            + `<script>ran()<\/script><style>*{display:none}</style><a href="javascript:ran()">y</a>`
            + `<iframe src="https://a.test"></iframe><svg><script>ran()<\/script></svg>`
            + `<form action="https://a.test"><input value="z"><button>go</button></form></p><!--EndFragment-->no`;
        cases.push([`<b>x</b><img src="https://127.0.0.1:1/a.png"><b>y</b>`, "~x|", hostile]);
        // Without the formatting.
        cases.push([`one two`, `~one <b>two|</b>`, null, true]);
        // A picture by itself, which is cut from the editor the second time.
        const picture = `<img src="data:image/gif;base64,R0lGODlhAQABAAAAACwAAAAAAQABAAA=">`;
        cases.push([picture, `~${picture}|`], [picture, `~${picture}|`, null, false, true]);
        // Of a table, Excel marks only the rows.
        cases.push([`<table><tbody><tr><td>1</td></tr></tbody></table><div><br></div>`, "~1|",
            "<table><!--StartFragment--><col width=64><tr><td>1</td></tr><!--EndFragment--></table>"]);
        cases.push([`<b>x</b>`, "~x|", `<i style="display: none !important">y</i><b>x</b>`]);
        // Too deep for most pages.
        cases.push(["x", "~x|", "<div>".repeat(100000) + "y"]);
        // A picture in a field, which keeps what is selected there.
        cases.push(["old", `~${picture}|`, null, true, false, true]);
        // Long enough to be read in several parts.
        const long = `<b>${"ä&amp;ö€".repeat(5000)}</b>`;
        cases.push([long, "~x|", long]);
        cases.push([`<b>Hello</b> <i>world</i>`, `~<b>Hello</b><span> </span><i>world|</i>`]);
        cases.push([`<pre>\na</pre><div>x y</div>`, `<pre>\n~\na</pre><svg><desc>no</desc><text>x</text></svg> y|`]);
        let number = -1, html = "", ran = 0;
        globalThis.ran = () => ran++;
        addEventListener("copy", event => {
            const [, , other] = cases[number];
            if (!other) return;
            event.clipboardData.setData("text/plain", "x");
            event.clipboardData.setData("text/html", other);
            event.preventDefault();
        });
        host.addEventListener("beforeinput", event => html = event.dataTransfer?.getData("text/html"));
        const begin = () => {
            host.innerHTML = html = "";
            select(cases[number][4] ? host : main, cases[number][1]);
            if (cases[number][4]) host.focus();
            document.title = `copy${number}`;
        };
        addEventListener("keyup", event => {
            if (event.key == "F2") {
                if (host.querySelector("img")) wrong.push(`${number} wasn't cut`);
                if (!cases[number][5]) return host.focus();
                field.value = "old";
                field.focus();
                field.select();
            }
            if (event.key != "Insert") return;
            if (number == cases.length) {
                if (!host.querySelector("b")) wrong.push("the menu pastes without formatting");
                // Long enough to notice if each one looks at all others.
                host.blur();
                select(main, `~<p>x</p>${"<p>y</p>".repeat(100000)}|`);
                number++;
                document.title = "many";
                return;
            }
            if (number > cases.length) {
                document.title = `done: ${wrong.join("; ")}!`;
                return;
            }
            if (number >= 0) {
                const [expected, , , isPlain, , isField] = cases[number];
                const is = isField ? field.value : plain(host.innerHTML);
                if (is != expected || !html != !!isPlain) wrong.push(`${number}: ${is}, ${html}`);
            }
            if (++number < cases.length) return begin();
            insert();
            if (ran) wrong.push("it ran");
            field.blur();
            select(main, "~<b>bold|</b>");
            host.innerHTML = "";
            document.title = "menu";
        });
        onload = () => say("end");
        </script>"##;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    say_and_look("formatted", pages, |browser| {
        const BOTH: &[u8] = &[37, 50];
        type_keys(browser, &[]);
        let titles = Titles::new(browser);
        write_in_front(browser, &[], "⎀");
        for number in 0..17 {
            titles.wait_for(|seen| seen.contains(&format!("copy{number}")));
            write_in_front(browser, CONTROL, if number == 9 { "x" } else { "c" });
            write_in_front(browser, &[], "②");
            let held = if number == 7 { BOTH } else { CONTROL };
            write_in_front(browser, held, "v");
            write_in_front(browser, &[], "⎀");
        }
        // A letter with Shift, and then the menu.
        titles.wait_for(|seen| seen.contains("menu"));
        write_in_front(browser, CONTROL, "c");
        click_with(browser, 1, 300, 84 + 150);
        write_in_front(browser, SHIFT, "a");
        write_in_front(browser, SHIFT, "→");
        click_with(browser, 3, 300, 84 + 150);
        std::thread::sleep(Duration::from_millis(700));
        type_keys(browser, &[116, 36]);
        std::thread::sleep(Duration::from_millis(700));
        write_in_front(browser, &[], "⎀");
        titles.wait_for(|seen| seen.contains("many"));
        write_in_front(browser, CONTROL, "c");
        write_in_front(browser, &[], "⎀");
        let seen = titles.wait_for(|seen| seen.contains("done"));
        let last = seen.last().unwrap();
        assert!(last.contains("done: !"), "{last}");
    });
}

/// A page can have parts in it that can't be edited, take an editor away while it's written in, and
/// have very large pictures in it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn typing_copes_with_what_pages_do() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><style>
        body { margin: 0; background: white }
        </style><main></main><textarea></textarea>
        <script>SAY
        const main = document.querySelector("main"), field = document.querySelector("textarea");
        const vanish = type => {
            main.innerHTML = "<div contenteditable>one</div>";
            main.firstChild.addEventListener(type, event => {
                if (event.key == "Control") return;
                main.firstChild.remove();
                getSelection().removeAllRanges();
            });
            main.firstChild.focus();
        };
        const parts = [
            () => {
                main.innerHTML = `<div contenteditable>Hi <i contenteditable="false">@name</i></div>`;
                main.firstChild.focus();
            },
            () => main.innerHTML = `<p>one</p><div contenteditable="false">two</div>
                <p>three <b style="display: inline-block">4</b> <button style="user-select: text">five</button></p><math
                ><mi>x</mi></math><pre><i style="user-select: none">1</i>six\n<i style="user-select: none">2</i>seven</pre>`,
            () => vanish("beforeinput"),
            () => vanish("keydown"),
            () => main.textContent = "one",
            () => {
                main.innerHTML = "<div contenteditable><p>-</p><i></i></div>";
                main.querySelector("i").dataset.large = "x".repeat(8e6);
                main.firstChild.focus();
                getSelection().collapse(main.querySelector("p").firstChild, 1);
            },
            () => {
                main.innerHTML = `<div contenteditable>Hi <i contenteditable="false">@name</i></div>`;
                main.firstChild.focus();
                getSelection().collapse(main.querySelector("i").firstChild, 2);
            },
            () => {
                main.textContent = "";
                field.value = "a";
                field.readOnly = true;
            },
            () => {
                field.value = "";
                field.readOnly = false;
                main.innerHTML = `<p style="text-transform: uppercase">  Die  große Straße</p>`;
                const text = main.firstChild.firstChild;
                getSelection().setBaseAndExtent(text, 10, text, 17);
            },
            // A password that was shown is hidden again before it's taken back.
            () => {
                main.innerHTML = "<input>";
                main.firstChild.onkeydown = ({ key, target }) => {
                    if (key == "Control") target.type = "password";
                };
                main.firstChild.focus();
            },
            // Each line has 16 letters.
            () => {
                main.innerHTML = `<div contenteditable style="font: 20px monospace; width: 16.5ch;
                    word-break: break-all">${"abcdefghijklmnop".repeat(4)}</div>`;
                main.firstChild.focus();
            },
            () => {},
        ];
        let number = 0;
        const next = () => {
            field.value = "";
            field.blur();
            getSelection().removeAllRanges();
            parts[number++]();
            document.title = `part${number}`;
        };
        addEventListener("keydown", event => {
            if (event.key == "Insert") field.focus();
            if (event.key != "F2") return;
            document.title = `${number}:${main.textContent.replace(/\s+/g, " ")}:${(main.querySelector("input") ?? field).value.trim().replaceAll("\n\n", "\n").replaceAll("\n", "/").replaceAll(" ", "_")}`;
            setTimeout(next, 200);
        }, true);
        onload = () => { next(); say("end"); };
        </script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    say_and_look("typing", pages, |browser| {
        type_keys(browser, &[]);
        let titles = Titles::new(browser);
        type Keys = (&'static [u8], &'static str);
        let steps: &[(&[Keys], &str)] = &[
            (
                &[(CONTROL, "ax"), (&[], "⎀"), (CONTROL, "v")],
                "1::Hi_@name",
            ),
            (
                &[(CONTROL, "ac"), (&[], "⎀"), (CONTROL, "v")],
                "2:onetwo three 4 fivex1six 2seven:one/two/three_4_five/x/six/seven",
            ),
            (&[(&[], "x")], "3::"),
            (&[(CONTROL, "b")], "4::"),
            // Nothing is selected.
            (&[(CONTROL, "cx")], "5:one:"),
            // The oldest steps are gone.
            (&[(&[], "a b c d"), (CONTROL, "zzzz")], "6:-a b:"),
            // The caret was in the name.
            (&[(&[], "x")], "7:Hi @namex:"),
            (&[(&[], "⎀x⌫")], "8::a"),
            // A letter can be two in capitals.
            (
                &[(CONTROL, "c"), (&[], "⎀"), (CONTROL, "v")],
                "9: Die große Straße:SSE_STRA",
            ),
            (
                &[(&[], "abc"), (CONTROL, "z"), (&[], "d"), (CONTROL, "z")],
                "10::abcd",
            ),
            (
                &[(&[], "⇲⇲1⇱⇲⇲↓2")],
                "11:abcdefghijklmnop1abcdefghijklmnopabcdefghijklmno2pabcdefghijklmnop:",
            ),
        ];
        for (number, (keys, expected)) in steps.iter().enumerate() {
            titles.wait_for(|seen| seen.contains(&format!("part{}", number + 1)));
            for (held, text) in *keys {
                write_in_front(browser, held, text);
            }
            write_in_front(browser, &[], "②");
            let seen = titles.wait_for(|seen| seen.contains(&format!("] {}:", number + 1)));
            let is_right = seen
                .iter()
                .any(|it| it.contains(&format!("] {expected} - ")));
            assert!(is_right, "{expected}: {seen:?}");
        }
    });
}

/// What the keyboard does in a part of a page that can be edited, and what the page hears of it.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn rich_text_can_be_written_with_the_keyboard() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><style>
        body { margin: 0; background: white }
        div { width: 600px; height: 300px; outline: 0; font: 20px/40px monospace }
        p { margin: 0 }
        </style><div contenteditable><p>one two</p><p>a</p><p>three <b>four</b></p></div>
        <script>SAY
        const host = document.querySelector("div");
        // The caret is a dot, and the other end of what's selected a tilde.
        const draw = node => {
            const { anchorNode, anchorOffset, focusNode, focusOffset } = getSelection();
            let text = "";
            const mark = at => {
                if (focusNode == node && focusOffset == at) text += ".";
                else if (anchorNode == node && anchorOffset == at) text += "~";
            };
            const parts = node.data ?? [...node.childNodes];
            for (let at = 0; at < parts.length; at++) {
                mark(at);
                const part = parts[at];
                text += typeof part == "string" ? part.replace(/\s/, "_")
                    : part.localName ? `${part.localName}(${draw(part)})` : draw(part);
            }
            mark(parts.length);
            return text;
        };
        let heard = [];
        let isLocked = false;
        let number = 0;
        for (const type of ["beforeinput", "input"]) host.addEventListener(type, event => {
            const isBefore = type == "beforeinput";
            const ranges = event.getTargetRanges().map(it => `${it.startOffset}-${it.endOffset}`);
            const pasted = event.dataTransfer?.getData("text/plain").replace(/\s/g, "_");
            if (!isBefore && heard.at(-1)?.startsWith(event.inputType)) heard[heard.length - 1] += "!";
            else heard.push([event.inputType, event.data ?? pasted, ...ranges]
                .filter(it => it != null).join("-").replace(/\s/g, "_"));
            if (isLocked) event.preventDefault();
        });
        addEventListener("keydown", event => {
            if (event.key == "Insert") isLocked = true;
            if (event.key != "F2") return;
            document.title = [`${++number}: ${draw(host)}`, ...heard].join(" ");
            heard = [];
        });
        onload = () => say("end");
        </script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    say_and_look("rich-text", pages, |browser| {
        const BOTH: &[u8] = &[37, 50];
        type_keys(browser, &[]);
        click(browser, 400, 84 + 20);
        let titles = Titles::new(browser);
        let steps: &[(&[u8], &str, &str)] = &[
            // Lines, words and letters.
            (&[], "↓", "p(one_two)p(a.)p(three_b(four))"),
            (&[], "↓", "p(one_two)p(a)p(three_b(f.our))"),
            (&[], "⇱→", "p(one_two)p(a)p(t.hree_b(four))"),
            (CONTROL, "→", "p(one_two)p(a)p(three._b(four))"),
            (SHIFT, "⇲", "p(one_two)p(a)p(three~_b(four.))"),
            (CONTROL, "⇱", "p(.one_two)p(a)p(three_b(four))"),
            (BOTH, "⇲", "p(~one_two)p(a)p(three_b(four.))"),
            (&[], "←", "p(.one_two)p(a)p(three_b(four))"),
            // Typing and deleting.
            (
                &[],
                "→→→x y",
                "p(onex_y._two)p(a)p(three_b(four)) insertText-x-3-3! insertText-_-4-4! insertText-y-5-5!",
            ),
            (
                CONTROL,
                "⌫",
                "p(onex_._two)p(a)p(three_b(four)) deleteWordBackward-5-6!",
            ),
            (
                &[],
                "⌫⌦",
                "p(onex.two)p(a)p(three_b(four)) deleteContentBackward-4-5! deleteContentForward-4-5!",
            ),
            (
                &[],
                "\n\n",
                "p(onex)p(br())p(.two)p(a)p(three_b(four)) insertParagraph-4-4! insertParagraph-0-0!",
            ),
            (
                SHIFT,
                "\n",
                "p(onex)p(br())p(br().two)p(a)p(three_b(four)) insertLineBreak-0-0!",
            ),
            (
                &[],
                "z",
                "p(onex)p(br())p(br()z.two)p(a)p(three_b(four)) insertText-z-0-0!",
            ),
            // Each step back, and forward again.
            (
                CONTROL,
                "z",
                "p(onex)p(br())p(br().two)p(a)p(three_b(four)) historyUndo-1-1!",
            ),
            (
                CONTROL,
                "z",
                "p(onex)p(br())p(.two)p(a)p(three_b(four)) historyUndo-0-0!",
            ),
            (
                CONTROL,
                "z",
                "p(onex)p(.two)p(a)p(three_b(four)) historyUndo-0-0!",
            ),
            (
                BOTH,
                "z",
                "p(onex)p(br())p(.two)p(a)p(three_b(four)) historyRedo-0-0!",
            ),
            (
                CONTROL,
                "zz",
                "p(onex.two)p(a)p(three_b(four)) historyUndo-0-0! historyUndo-0-0!",
            ),
            // Cutting, pasting and formatting.
            (CONTROL, "ax", "p(.b(br())) deleteByCut-0-4!"),
            (
                &[],
                "q\n",
                "p(b(q))p(.br()) insertText-q-0-0! insertParagraph-1-1!",
            ),
            (
                CONTROL,
                "v",
                "p(b(q))p(onextwo)p(a)p(three_b(four.)) insertFromPaste-onextwo__a__three_four-0-0!",
            ),
            (CONTROL, "ac", "p(b(~q))p(onextwo)p(a)p(three_b(four.))"),
            (&[], "→", "p(b(q))p(onextwo)p(a)p(three_b(four.))"),
            (SHIFT, "↑", "p(b(q))p(onextwo)p(a.)p(three_b(four~))"),
            (
                CONTROL,
                "b",
                "p(b(q))p(onextwo)p(a.)p(b(three_four~)) formatBold-1-4!",
            ),
            // The page doesn't want this.
            (
                &[],
                "⎀w⌫\n",
                "p(b(q))p(onextwo)p(a.)p(b(three_four~)) insertText-w-1-4 deleteContentBackward-1-4 insertParagra…",
            ),
            (
                CONTROL,
                "vxz",
                "p(b(q))p(onextwo)p(a.)p(b(three_four~)) insertFromPaste-q__onextwo__a__three_four-1-4 deleteByCu…",
            ),
        ];
        for (number, (held, keys, expected)) in steps.iter().enumerate() {
            write_in_front(browser, held, keys);
            std::thread::sleep(Duration::from_millis(100));
            write_in_front(browser, &[], "②");
            let start = format!("] {}: ", number + 1);
            let seen = titles.wait_for(|title| title.contains(&start));
            let (_, seen) = seen.last().unwrap().split_once(&start).unwrap();
            let seen = seen.strip_suffix(" - RustyBrowser").unwrap();
            assert_eq!(seen, *expected, "{keys:?}");
        }
    });
}

/// An input method that shows two previews for F7, and then writes two letters for F8.
#[cfg(target_os = "linux")]
struct InputMethod(bool);

#[cfg(target_os = "linux")]
impl<S: xim::Server<XEvent = KeyPressEvent>> xim::ServerHandler<S> for InputMethod {
    type InputContextData = ();
    type InputStyleArray = [xim::InputStyle; 2];

    fn new_ic_data(&mut self, _: &mut S, _: xim::InputStyle) -> Result<(), xim::ServerError> {
        Ok(())
    }

    fn input_styles(&self) -> Self::InputStyleArray {
        use xim::InputStyle as Style;
        [
            Style::PREEDIT_CALLBACKS | Style::STATUS_NOTHING,
            Style::PREEDIT_NOTHING | Style::STATUS_NOTHING,
        ]
    }

    fn filter_events(&self) -> u32 {
        1
    }

    fn handle_connect(&mut self, _: &mut S) -> Result<(), xim::ServerError> {
        Ok(())
    }

    fn handle_create_ic(
        &mut self,
        server: &mut S,
        context: &mut xim::UserInputContext<()>,
    ) -> Result<(), xim::ServerError> {
        server.set_event_mask(&context.ic, 1, 0)
    }

    fn handle_destroy_ic(
        &mut self,
        _: &mut S,
        _: xim::UserInputContext<()>,
    ) -> Result<(), xim::ServerError> {
        Ok(())
    }

    fn handle_reset_ic(
        &mut self,
        _: &mut S,
        _: &mut xim::UserInputContext<()>,
    ) -> Result<String, xim::ServerError> {
        Ok(String::new())
    }

    fn handle_set_focus(
        &mut self,
        _: &mut S,
        _: &mut xim::UserInputContext<()>,
    ) -> Result<(), xim::ServerError> {
        Ok(())
    }

    fn handle_unset_focus(
        &mut self,
        _: &mut S,
        _: &mut xim::UserInputContext<()>,
    ) -> Result<(), xim::ServerError> {
        Ok(())
    }

    fn handle_set_ic_values(
        &mut self,
        _: &mut S,
        _: &mut xim::UserInputContext<()>,
    ) -> Result<(), xim::ServerError> {
        Ok(())
    }

    fn handle_forward_event(
        &mut self,
        server: &mut S,
        context: &mut xim::UserInputContext<()>,
        event: &KeyPressEvent,
    ) -> Result<bool, xim::ServerError> {
        match event.detail {
            73 => {
                self.0 = !self.0;
                server.preedit_draw(&mut context.ic, if self.0 { "k" } else { "かな" })?;
            }
            74 => {
                server.preedit_draw(&mut context.ic, "")?;
                server.commit(&context.ic, "漢字")?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
impl InputMethod {
    fn start(screen: &Screen) {
        let (ready, is_ready) = channel();
        let name = screen.name.clone();
        std::thread::spawn(move || {
            let (display, screen) = x11rb::connect(Some(&name)).unwrap();
            let locales = xim::ALL_LOCALES;
            let server = xim::x11rb::X11rbServer::init(&display, screen, INPUT_METHOD, locales);
            let mut server = server.unwrap();
            ready.send(()).unwrap();
            let (mut connections, mut method) = (xim::XimConnections::new(), Self(false));
            while let Ok(event) = display.wait_for_event() {
                let _ = server.filter_event(&event, &mut connections, &mut method);
            }
        });
        is_ready.recv().unwrap();
    }
}

/// Words come to where they were begun, whatever the page does with its editor meanwhile.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn input_methods_write_into_editors() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><main></main><textarea></textarea>
        <script>SAY
        const main = document.querySelector("main"), field = document.querySelector("textarea");
        let heard = [], keys = 0;
        const edit = (html, change = () => {}) => {
            main.innerHTML = `<div contenteditable>${html}</div>`;
            const [host] = main.children;
            for (const type of ["compositionstart", "compositionend", "input"]) {
                host.addEventListener(type, event => {
                    heard.push(`${type[11] ?? "i"}${event.data ?? ""}${event.isComposing ? "" : "!"}`);
                    if (type == "input") change(host);
                });
            }
            host.focus();
            getSelection().selectAllChildren(host);
            getSelection().collapseToEnd();
        };
        const parts = [
            () => edit("ab"),
            // The page moves the caret away.
            () => edit("ab", () => getSelection().collapse(main.firstChild, 0)),
            // It makes everything again, as some editors do.
            () => edit("<p>ab</p>", host => {
                host.innerHTML = `<p><b>${host.textContent}</b></p>`;
                getSelection().collapse(host.querySelector("b").firstChild, host.textContent.length);
            }),
            // It writes something else, and that stays.
            () => edit("ab", host => {
                if (heard.length > 2) return;
                host.textContent = "other";
                getSelection().collapse(host.firstChild, 5);
            }),
            // It takes the editor away from the person in the middle of a word.
            () => edit("ab", host => {
                host.contentEditable = "false";
                host.blur();
            }),
            () => { main.textContent = ""; field.focus(); },
        ];
        let number = -1;
        const next = () => {
            [heard, keys, field.value] = [[], 0, ""];
            parts[++number]?.();
            setTimeout(() => document.title = `part${number}`, 200);
        };
        addEventListener("keydown", event => {
            if (["F7", "F8"].includes(event.key)) keys++;
            if (event.key == "Insert") next();
            if (event.key != "F2") return;
            document.title = `${number}: ${main.innerHTML.replace(/<.?div.*?>/g, "")}${field.value} ${heard.join()} ${keys}.`;
        }, true);
        onload = () => say("end");
        </script>"#;
    say_and_look(
        INPUT_METHOD,
        &[("/", "Content-Type: text/html", PAGE)],
        |browser| {
            type_keys(browser, &[]);
            let titles = Titles::new(browser);
            let whole = "s!,ik,iかな,i漢字,e漢字!,i漢字!";
            let steps = [
                format!("ab漢字 {whole} 0"),
                format!("ab漢字 {whole} 0"),
                format!("<p><b>ab漢字</b></p> {whole} 0"),
                "other s!,ik,e漢字!,i漢字! 0".to_owned(),
                // The page gets the other two keys itself.
                "abk s!,ik,e! 2".to_owned(),
                "漢字 0".to_owned(),
            ];
            for (number, expected) in steps.iter().enumerate() {
                write_in_front(browser, &[], "⎀");
                titles.wait_for(|seen| seen.contains(&format!("part{number}")));
                for key in ["⑦", "⑦", "⑧", "②"] {
                    write_in_front(browser, &[], key);
                    std::thread::sleep(Duration::from_millis(200));
                }
                let seen = titles.wait_for(|seen| seen.contains(&format!("] {number}: ")));
                let seen = seen.last().unwrap();
                assert!(seen.contains(&format!("{number}: {expected}.")), "{seen}");
                // One step back takes the whole word away, in a text field, too.
                if number == 0 || number == 5 {
                    write_in_front(browser, CONTROL, "z");
                    write_in_front(browser, &[], "②");
                    let expected = ["] 0: ab s", "] 5: 0"][number / 5];
                    let seen = titles.wait_for(|seen| seen.contains(expected));
                    assert!(seen.last().unwrap().contains(expected), "{seen:?}");
                }
            }
        },
    );
}

/// The caret stops at each letter, and finds its way through lines of any length.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_caret_moves_by_what_is_shown() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><style>
        body { margin: 0; font: 20px/40px monospace } div { width: 600px; outline: 0 } p { margin: 0 }
        </style><div contenteditable></div>
        <script>SAY
        const host = document.querySelector("div");
        const show = () => {
            const { focusNode, focusOffset } = getSelection();
            const range = new Range();
            range.setStart(host, 0);
            range.setEnd(focusNode, focusOffset);
            return range.toString().length;
        };
        // Starts at the bar, and then has where the caret is after each step.
        const wrong = [];
        const check = (html, ...steps) => {
            host.innerHTML = html;
            const texts = document.createTreeWalker(host, NodeFilter.SHOW_TEXT);
            while (texts.nextNode()) {
                const at = texts.currentNode.data.indexOf("|");
                if (at < 0) continue;
                texts.currentNode.deleteData(at, 1);
                getSelection().collapse(texts.currentNode, at);
            }
            const is = [];
            for (const [direction, by] of steps) {
                getSelection().modify("move", direction, by);
                is.push(show());
            }
            const wanted = steps.map(it => it[2]);
            if (is.join() != wanted.join()) wrong.push(`${html.slice(0, 60)}: ${is} instead of ${wanted}`);
        };
        onload = () => {
            const [on, back] = ["forward", "backward"];
            const all = (direction, ...places) => places.map(it => [direction, "character", it]);
            const big = text => `<p style="text-transform: uppercase">${text}</p>`;
            check(big("|aßb"), ...all(on, 1, 2, 3), ...all(back, 2, 1, 0));
            check(big("  |ßﬁ  ß"), ...all(on, 3, 4, 6, 7), ...all(back, 6, 4, 3, 2));
            check(big("große |Straße"), [on, "word", 12], [back, "word", 6], [back, "word", 0]);
            // Up and down, but not into the middle of a letter.
            check("<p>abcdefgh</p><p>abc|</p>", [back, "line", 3], [on, "line", 11]);
            check("<p>👩‍👧👩‍👧👩‍👧</p><p>a|bc</p>", [back, "line", 0]);
            check("<p>👩‍👧👩‍👧👩‍👧</p><p>abc|</p>", [back, "line", 5]);
            // To the ends of lines, also of those that break without a space: 50 letters fit.
            const ten = "abcdefghij";
            const wide = ten.repeat(12);
            check(`<p style="word-break: break-all">ab|${wide.slice(2)}</p>`, [on, "lineboundary", 50],
                [on, "line", 100], [back, "line", 50], [back, "line", 0]);
            check(`<p style="word-break: break-all">ab|${wide.slice(2)}</p>`, [on, "lineboundary", 50],
                [on, "lineboundary", 50], [back, "lineboundary", 0], [on, "lineboundary", 50],
                [on, "line", 100], [on, "lineboundary", 100], [back, "lineboundary", 50], [on, "line", 100]);
            check(`<p style="width: 1ch; word-break: break-all">|abcd</p>`, [on, "lineboundary", 1],
                [on, "line", 2], [on, "line", 3], [back, "line", 2], [on, "line", 3]);
            const break_all = `style="word-break: break-all"`;
            check(`<p ${break_all}><b>ab|${wide.slice(2, 50)}</b>${ten}</p>`, [on, "lineboundary", 50],
                [on, "lineboundary", 50]);
            check(`<p ${break_all}><b>ab|${wide.slice(2, 45)}</b>${ten}</p>`, [on, "lineboundary", 50]);
            // The space between the lines isn't drawn.
            check(`<p style="width: 5ch">one| two</p>`, [on, "lineboundary", 3], [on, "line", 7],
                [back, "line", 3], [back, "lineboundary", 0]);
            check(`<p style="width: 5ch">one| two</p>`, [back, "lineboundary", 0]);
            check("<p dir=rtl>א|ב ג</p><p dir=rtl>דהו</p>", [on, "lineboundary", 4], [on, "line", 7]);
            check("<p>one| two</p><p>three</p>", [on, "lineboundary", 7], [back, "lineboundary", 0],
                [on, "line", 7]);
            // A very long line.
            const start = performance.now();
            check(`<p style="white-space: nowrap">${ten.repeat(20000)}</p><p>a|b</p>`, [back, "line", 1],
                [on, "lineboundary", 200000], [on, "line", 200002], [back, "line", 200000],
                [back, "lineboundary", 0], [on, "character", 1]);
            say(wrong.join("; "));
            say(performance.now() - start < 10000 ? "soon" : `${performance.now() - start} ms`);
            say("end");
        };
        </script>"#;
    let said = say_and_look("caret", &[("/", "Content-Type: text/html", PAGE)], |_| ()).0;
    assert_eq!(said, ["", "soon"]);
}

/// Each line has what the command makes of it. The caret is at the bar.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn editing_commands_keep_the_text() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><div contenteditable></div>
        <script>SAY
        const host = document.querySelector("div");
        // Each letter of the last one is a further command: delete, or write an x.
        const edit = (html, command, value, more = "") => {
            host.innerHTML = html;
            const texts = document.createTreeWalker(host, NodeFilter.SHOW_TEXT);
            const ends = [];
            while (texts.nextNode()) for (const sign of ["~", "|"]) {
                const at = texts.currentNode.data.indexOf(sign);
                if (at < 0) continue;
                texts.currentNode.deleteData(at, 1);
                ends.push(texts.currentNode, at);
            }
            getSelection().setBaseAndExtent(...ends, ...(ends.length == 2 ? ends : []));
            document.execCommand(command, false, value);
            for (const key of more) document.execCommand(key == "d" ? "delete" : "insertText", false, "x");
            return host.innerHTML.replaceAll("&nbsp;", "_");
        };
        onload = () => {
            const list = "<ul><li>one</li><li>two</li></ul>", red = '#ff0000';
            const row = "<table><tbody><tr>";
            for (const [expected, ...rest] of [
                ["😀hix there", "😀hi|&nbsp;there", "insertText", "x"],
                ["😀h there", "😀hi|&nbsp;there", "delete"],
                ["aone two_ threeb", "a|b", "insertText", "one two  three"],
                ["ab", "a😀|b", "delete"],
                ["ab", "a|👩‍👧b", "forwardDelete"],
                ["a", "a😀|", "delete"],
                [`<ul>${list}<li>three</li></ul>`,
                    "<ul><li>on|e<ul><li>two</li></ul>three</li></ul>", "indent"],
                ["<ul><li>one</li><li>two</li><li>three</li></ul>",
                    "<ul><li>one<ul><li>|two</li></ul>three</li></ul>", "delete"],
                ["a", "|a", "fontSize", ".5"],
                ["a", "|a", "fontSize", "3000000000"],
                // Line breaks, double spaces, and what can't be edited.
                ["onetwo", "one<br>|two", "delete"],
                ["onetwo", "one|<br>two", "forwardDelete"],
                ["<p>one</p><p><br></p><p><br></p>", "<p>one</p><p>|<br></p>", "insertParagraph"],
                ["a_ xb", "a&nbsp; |b", "insertText", "x"],
                ["a _ b", "a&nbsp; |b", "insertText", " "],
                ["a_ b", `a <i contenteditable="false">@name</i>| b`, "delete"],
                ["a_ b", `a |<i contenteditable="false">@name</i> b`, "forwardDelete"],
                // An empty line stays, and what is no text counts.
                ["one<br><br>", "one<br>t|", "delete"],
                ["one<br><b><br></b>", "one<br><b>t|</b>", "delete"],
                ["one<br><b>x</b>", "one<br><b>t|</b>", "delete", "", "x"],
                ["one<br><b>x</b>", "one<br><b>~two|</b>", "insertText", "x"],
                ["one<br>", "one<br>t|", "delete", "", "d"],
                ["on<br>", "one<br>t|", "delete", "", "dd"],
                ["one<br>x<br>", "one<br>t|", "delete", "", "x"],
                ["one<br><br>", "one<br>\nt|", "delete"],
                ["one<br><br>", "one<br>\n t|\n", "delete"],
                ["<p>one<br></p><br>", `<p>one<br></p><i contenteditable="false">@name</i>|`, "delete"],
                ["one<br><br>three", "one<br>~two|<br>three", "delete"],
                ["one<br>", "one<br>|<br>", "delete"],
                ["<p>one</p><p><br></p>",
                    `<p>one</p><p><i contenteditable="false">@name</i>|</p>`, "delete"],
                ["<p>one</p><p><br></p>",
                    `<p>one</p><p>|<i contenteditable="false">@name</i></p>`, "forwardDelete"],
                [`one<input>`, `one<br>|<input>`, "delete"],
                ["one", `one<input>|`, "delete"],
                ["one", `|<input>one`, "forwardDelete"],
                // Also in bold text, next to a picture, and with a comment.
                ["<b>one<br></b>", "<b>one<br>|<br></b>", "delete"],
                ["<b>onetwo</b>", "<b>one<br>|two</b>", "delete"],
                ["<b>onetwo</b>", "<b>one|<br>two</b>", "forwardDelete"],
                ["a <img>x b", "a <img>| b", "insertText", "x"],
                ["a x<img> b", "a |<img> b", "insertText", "x"],
                ["one<br><!--c--><br>", "one<br><!--c-->t|", "delete"],
                ["one<br><!--c--><br>", "one<br><!--c--> t|", "delete"],
                // Hidden parts aren't in the way, and blocks that can't be edited go as a whole.
                [`on<i contenteditable="false" hidden="">2</i>`,
                    `one<i contenteditable="false" hidden>2</i>|`, "delete"],
                [`<i contenteditable="false" hidden="">2</i>ne`,
                    `|<i contenteditable="false" hidden>2</i>one`, "forwardDelete"],
                ["on", "one<wbr>|", "delete"],
                ["<p>one</p><p>two</p>",
                    `<p>one</p><div contenteditable="false">@name</div><p>|two</p>`, "delete"],
                ["<p>one</p><p>two</p>",
                    `<p>one|</p><div contenteditable="false">@name</div><p>two</p>`, "forwardDelete"],
                // A table keeps its cells.
                [`${row}<td contenteditable="false">one</td><td>two</td></tr></tbody></table>`,
                    `${row}<td contenteditable="false">one</td><td>|two</td>`, "delete"],
                [`${row}<td>one</td><td contenteditable="false">two</td></tr></tbody></table>`,
                    `${row}<td>one|</td><td contenteditable="false">two</td>`, "forwardDelete"],
                [`<table><colgroup><col><col></colgroup><tbody><tr><td>one</td></tr></tbody></table>`,
                    `<table><colgroup><col><col></colgroup><tr><td>|one</td></tr></table>`, "delete"],
                [`<table><caption>one</caption><colgroup><col></colgroup></table>`,
                    `<table><caption>one|</caption><colgroup><col></colgroup></table>`, "forwardDelete"],
                [`${row}<td><p>onetwo</p></td></tr></tbody></table>`,
                    `${row}<td><p>one</p><p contenteditable="false" hidden>x</p><p>|two</p></td>`, "delete"],
                [`${row}<td>one</td><td hidden="" contenteditable="false">x</td><td>two</td></tr></tbody></table>`,
                    `${row}<td>one</td><td hidden contenteditable="false">x</td><td>|two</td>`, "delete"],
                [`${row}<td>one</td><td hidden="" contenteditable="false">x</td><td>two</td></tr></tbody></table>`,
                    `${row}<td>one|</td><td hidden contenteditable="false">x</td><td>two</td>`, "forwardDelete"],
                [`${row}<td>one</td><td>two</td></tr></tbody></table>`,
                    `${row}<td>one|</td><td>two</td>`, "forwardDelete"],
                // Hidden blocks that can't be edited don't keep paragraphs apart.
                ["<p>onetwo</p>",
                    `<p>one</p><div contenteditable="false" hidden>x</div><p>|two</p>`, "delete"],
                ["<p>onetwo</p>",
                    `<p>one|</p><div contenteditable="false" hidden>x</div><p>two</p>`, "forwardDelete"],
                // An empty line in bold goes with one key.
                ["<p>one</p><p>two</p>", "<p>one</p><p><b>|<br></b></p><p>two</p>", "forwardDelete"],
                ["<p>one</p><p>two</p>", "<p>one</p><p><b>|<br></b></p><p>two</p>", "delete"],
                ["one<br><b></b>two", "one<br><b>|<br></b>two", "forwardDelete"],
                // A drawing goes with the selection.
                ["ad", "a~b<svg></svg>c|d", "delete"],
                ["ad", "a~b<math><mi>x</mi></math>c|d", "delete"],
                ["ab", "a<svg></svg>|b", "delete"],
                // Selected, they go with the rest.
                ["ad", `a~b<i contenteditable="false">@name</i>c|d`, "delete"],
                ["a", `a~b<i contenteditable="false">@name</i>|`, "delete"],
                ["xd", `~<i contenteditable="false">@name</i>c|d`, "insertText", "x"],
                // Sizes stay.
                [`<b><font size="5">one</font></b>`, `<font size="5">~one|</font>`, "bold"],
                [`<font size="5"><font color="${red}">one</font></font>`,
                    `<font size="5"><font color="blue">~one|</font></font>`, "foreColor", red],
                // In the order that they had.
                ["<blockquote><p>1</p><p>2</p></blockquote><p>3</p><blockquote><p>4</p><p>5</p></blockquote>",
                    "<blockquote><p>1</p><p>2</p><p>|3</p><p>4</p><p>5</p></blockquote>", "outdent"],
                // What is hidden stays.
                [`<blockquote><p>1</p><i hidden="">2</i></blockquote><p>3</p>`,
                    `<blockquote><p>1</p><i hidden>2<br></i><p>|3</p></blockquote>`, "outdent"],
            ]) {
                const edited = edit(...rest);
                if (edited != expected) say(`${rest} makes ${edited}`);
            }
            // What is around it, or in it, has no box of its own.
            const around = document.body;
            around.style.display = "contents";
            for (const [expected, ...rest] of [
                ["<div>one</div><div>tw</div>", "<div>one</div><div>two|</div>", "delete"],
                [`<p style="display: contents">one</p><p>tw</p>`,
                    `<p style="display: contents">one</p><p>two|</p>`, "delete"],
            ]) {
                const edited = edit(...rest);
                if (edited != expected) say(`${rest} makes ${edited}`);
            }
            host.innerHTML = "<div>one</div><div>two<br></div>";
            getSelection().setBaseAndExtent(
                host.firstChild.firstChild, 2, host.lastChild.firstChild, 1);
            document.execCommand("delete");
            say(host.textContent);
            around.style.display = "";
            host.innerHTML = "<div>one</div>\n<div>two</div>";
            getSelection().collapse(host, 1);
            document.execCommand("insertParagraph");
            say(host.textContent.replaceAll("\n", ""));
            // Behind everything, and before it.
            host.innerHTML = "one";
            for (const at of [1, 0]) {
                getSelection().collapse(host, at);
                say(`${document.execCommand("delete")}_${host.textContent}`);
            }
            // What is around it stays.
            host.insertAdjacentHTML("beforebegin", "<h1>Title</h1>");
            host.insertAdjacentHTML("afterend", "<button>Send</button>");
            host.innerHTML = "\n<p>one</p>\n";
            for (const [at, command] of [[0, "delete"], [3, "forwardDelete"]]) {
                getSelection().collapse(host.querySelector("p").firstChild, at);
                document.execCommand(command);
            }
            say(`${host.textContent.trim()}_${document.querySelectorAll("h1, button").length}`);
            // Also if it's no usual block.
            host.contentEditable = "inherit";
            for (const text of ["<i>Name</i><br>Age: |30<br>", "<div>\n|30\n</div>", "<dl>|30</dl>"]) {
                const [before, after] = text.split("|30");
                const name = before == "<dl>" ? "dt" : "span";
                host.innerHTML = `${before}<${name} contenteditable style="display: block">\n30</${name}>${after}`;
                const around = host.querySelectorAll("*").length, [edited] = host.getElementsByTagName(name);
                getSelection().collapse(edited.firstChild, name == "dt" ? 1 : 2);
                document.execCommand(name == "dt" ? "delete" : "insertParagraph");
                const added = edited.querySelectorAll("*").length;
                say(`${host.querySelectorAll("*").length - around - added}_${edited.textContent.trim()}_${added}`);
            }
            // Nor does a page lose the editor itself with its formatting.
            host.innerHTML = "<p>a<span contenteditable><b>one</b></span>b</p>";
            getSelection().selectAllChildren(host.querySelector("span"));
            document.execCommand("removeFormat");
            say(host.querySelectorAll("span, b").length + host.textContent);
            // The part that can be edited ends before the line does.
            host.innerHTML = "<span contenteditable>one</span><br>";
            getSelection().collapse(host.firstChild.firstChild, 3);
            document.execCommand("forwardDelete");
            document.execCommand("insertText", false, "x");
            say(host.textContent);
            // Long lines don't take long, and keep their spaces.
            host.contentEditable = "true";
            host.textContent = "ab";
            getSelection().collapse(host.firstChild, 1);
            const line = "  one two  three&".repeat(20000), began = performance.now();
            document.execCommand("insertText", false, line);
            const took = performance.now() - began;
            if (host.innerText.replaceAll("\u{a0}", " ") != `a${line}b` || took > 10000) say(`line ${took}`);
            host.contentEditable = "inherit";
            // The caret starts before a wide space, which is shown.
            host.innerHTML = "<p contenteditable>\n \u3000one</p>";
            getSelection().removeAllRanges();
            host.firstChild.focus();
            say(getSelection().focusOffset);
            // It also goes there from another part of the page.
            host.innerHTML = "<p>one</p><p contenteditable>two</p>";
            getSelection().collapse(host.firstChild.firstChild, 2);
            host.lastChild.focus();
            say(getSelection().focusNode.data);
            say("end");
        };
        </script>"#;
    let said = say_and_look("editing", &[("/", "Content-Type: text/html", PAGE)], |_| ()).0;
    assert_eq!(
        said,
        [
            "onwo", "onetwo", "true_on", "false_on", "one_2", "0_30_1", "0_30_1", "0_30_0",
            "1aoneb", "onex", "2", "two"
        ]
    );
}

/// Also in frames, of the same and of other sites. The pages around them move there, too.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn words_can_be_found_in_frames() {
    const HTML: &str = "Content-Type: text/html";
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title>
        <style>body { margin: 0 } div { height: 3000px } iframe { display: block; height: 200px }</style>
        <p>A word</p><iframe src="/last" style="display: none"></iframe><div></div>
        <iframe id="far" src="FAR/far"></iframe><div></div><iframe id="gone" src="/last"></iframe>
        <iframe src="/last" style="height: 0; border: 0"></iframe>
        <iframe src="/last" style="visibility: hidden"></iframe><iframe id="last" src="/last"></iframe>
        <script>SAY
        let number = 0;
        const show = text => { document.title = `${++number}: ${text}`; };
        const is_in_view = it => {
            const { top, bottom } = it.getBoundingClientRect();
            return top >= 0 && bottom <= innerHeight;
        };
        onmessage = ({ data }) => show(`inside ${data}`);
        onresize = () => show(`size ${innerHeight}`);
        onload = () => setTimeout(() => {
            // It keeps its size.
            gone.style.display = "none";
            onscroll = () => show(
                `at ${scrollY == 0 ? "top" : is_in_view(far) ? "far" : is_in_view(last)}`);
            say("end");
        }, 500);
        </script>"#;
    let pages = &[
        ("/", HTML, PAGE),
        (
            "/far",
            HTML,
            r#"<p>word</p><div style="height: 2000px"></div><p>word</p>
            <script>onscroll = () => parent.postMessage(scrollY > 0, "*")</script>"#,
        ),
        ("/last", HTML, "<p>The last word</p>"),
    ];
    say_and_look("found-in-frames", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |part: &str| {
            let seen = titles.wait_for(|title| title.contains(part));
            let last = seen.last().filter(|title| title.contains(part));
            last.unwrap_or_else(|| panic!("no {part} in {seen:?}"));
            rest(browser);
        };
        type_keys(browser, &[]);
        write(browser, CONTROL, "f");
        next("size");
        write(browser, &[], "word");
        rest(browser);
        // Only one page moves each time.
        for (held, place) in [
            (&[][..], "2: at far"),
            (&[], "3: inside true"),
            (&[], "4: at true"),
            (&[], "5: at top"),
            (SHIFT, "6: at true"),
            (SHIFT, "7: at far"),
            (SHIFT, "8: inside false"),
            (SHIFT, "9: at top"),
        ] {
            write(browser, held, "\n");
            next(place);
        }
    });
}

/// A frame that has hung, or a page that takes its time, doesn't keep the others from being searched.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn words_are_found_around_a_frame_that_has_hung() {
    const HTML: &str = "Content-Type: text/html";
    let pages = &[
        (
            "/",
            HTML,
            r#"<!DOCTYPE html><title>page</title><p>A word</p><iframe src="FAR/busy"></iframe>
            <div style="height: 3000px"></div><p>word</p><script>SAY
            let number = 0;
            onmessage = () => setTimeout(() => {
                onscroll = () => {
                    document.title = `${++number}: ${scrollY == 0 ? "top" : "end"}`;
                };
                say("end");
            }, 500);</script>"#,
        ),
        (
            "/busy",
            HTML,
            r#"<script>parent.postMessage("", "*"); setTimeout(() => { for (;;); }, 200)</script>"#,
        ),
    ];
    say_and_look("found-around-hung", pages, |browser| {
        let titles = Titles::new(browser);
        type_keys(browser, &[]);
        write(browser, CONTROL, "f");
        rest(browser);
        write(browser, &[], "word");
        std::thread::sleep(Duration::from_secs(1));
        for place in ["1: end", "2: top"] {
            write(browser, &[], "\n");
            let seen = titles.wait_for(|title| title.contains(place));
            let last = seen.last().filter(|title| title.contains(place));
            assert!(last.is_some(), "no {place} in {seen:?}");
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// The person finds a page again in the history, among the bookmarks and below the address, and can
/// open a tab again after closing it. The page counts how often it was opened.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn pages_can_be_found_again() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><script>SAY
        const number = (Number(localStorage.count) || 0) + 1;
        localStorage.count = number;
        onload = () => setTimeout(() => {
            document.title = `apple ${number}`;
            if (number == 1) say("end");
            if (number == 5) setTimeout(() => {
                history.replaceState(0, "", "/named");
                document.title = "Error loading page";
            }, 1000);
        }, 500);
        </script>"#;
    let pages = &[
        ("/", "Content-Type: text/html", PAGE),
        ("/named", "Content-Type: text/html", PAGE),
    ];
    say_and_look("found-pages", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |number: u8| {
            let name = format!("apple {number}");
            let seen = titles.wait_for(|title| title.contains(&name));
            assert!(
                seen.iter().any(|title| title.contains(&name)),
                "{number}: {seen:?}"
            );
        };
        let hold = |held: &[u8], keys: &str| {
            write(browser, held, keys);
            rest(browser);
        };
        type_keys(browser, &[]);
        hold(CONTROL, "d");
        hold(CONTROL, "t");
        hold(CONTROL, "h");
        hold(&[], "apple");
        hold(&[], "\n");
        next(2);
        hold(CONTROL, "w");
        hold(&[CONTROL[0], SHIFT[0]], "t");
        next(3);
        hold(CONTROL, "t");
        hold(&[CONTROL[0], SHIFT[0]], "o");
        hold(&[], "apple");
        hold(&[], "\n");
        next(4);
        hold(CONTROL, "t");
        hold(&[], "apple");
        const DOWN: u8 = 116;
        type_keys(browser, &[DOWN]);
        hold(&[], "\n");
        next(5);
        // Any page can call itself that.
        let seen = titles.wait_for(|title| title.contains("Error loading"));
        assert!(seen.last().unwrap().contains("Error loading"), "{seen:?}");

        // An address where nothing answers isn't one to go back to.
        hold(CONTROL, "l");
        hold(&[], "127.0.0.1:1/gone\n");
        let is_error = |title: &str| title.contains("127.0.0.1:1]") && title.contains("Error");
        let seen = titles.wait_for(is_error);
        assert!(is_error(seen.last().unwrap()), "{seen:?}");
        hold(CONTROL, "t");
        hold(CONTROL, "h");
        hold(&[], "gone");
        hold(&[], "\n");
        hold(&[], "\x1b");
        hold(CONTROL, "h");
        hold(&[], "named");
        hold(&[], "\n");
        let seen = titles.wait_for(|title| title.contains("apple 6"));
        assert!(seen.last().unwrap().contains("apple 6"), "{seen:?}");
        assert!(
            !seen.iter().any(|title| title.contains("Error")),
            "{seen:?}"
        );
    });
}

/// The person puts a page in a folder, and opens it from the bookmark bar. The bar takes room from the
/// page, which tells how much it has.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_bookmark_opens_from_its_folder_on_the_bar() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title><script>SAY
        const number = (Number(localStorage.count) || 0) + 1;
        localStorage.count = number;
        const usual = innerHeight;
        onload = () => {
            document.title = `opened ${number}`;
            say("end");
            onresize = () => document.title = `opened ${number}, ${usual - innerHeight} less`;
        };
        </script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    say_and_look("bookmark-bar", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |wanted: &str| {
            let seen = titles.wait_for(|title| title.contains(wanted));
            assert!(
                seen.iter().any(|title| title.contains(wanted)),
                "no {wanted} in {seen:?}"
            );
        };
        let pause = || rest(browser);
        type_keys(browser, &[]);
        next("opened 1");
        write(browser, CONTROL, "d");
        pause();
        // From the name to the folder.
        write(browser, &[], "\twork\n");
        pause();
        write(browser, &[CONTROL[0], SHIFT[0]], "b");
        next("opened 1, 34 less");
        write(browser, CONTROL, "t");
        pause();
        click(browser, 40, 100);
        pause();
        click(browser, 60, 140);
        next("opened 2");
        write(browser, &[CONTROL[0], SHIFT[0]], "b");
        next("opened 2, -34 less");
    });
}

/// Pages that offer it become dark, with a background to go with the text. All others stay light.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn settings_change_pages_at_once() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title>
        <meta name="color-scheme" content="light dark">
        <iframe src="/plain" style="width: 90vw; height: 200px"></iframe><script>SAY
        const usual = innerWidth;
        const color = page => page.getComputedStyle(page.document.body).color;
        setInterval(() => {
            document.title = `now ${usual / innerWidth} ${color(self)} ${color(frames[0])}`;
        }, 100);
        onload = () => say("end");</script>"#;
    const LIGHT: &str = "rgb(232, 232, 232)";
    const BLACK: &str = "rgb(0, 0, 0)";
    const HTML: &str = "Content-Type: text/html";
    let pages = &[("/", HTML, PAGE), ("/plain", HTML, "<body>plain")];
    say_and_look("settings", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |zoom: &str, color: &str| {
            let wanted = format!("now {zoom} {color} {BLACK}");
            let seen = titles.wait_for(|title| title.contains(&wanted));
            assert!(
                seen.iter().any(|title| title.contains(&wanted)),
                "no {wanted} in {seen:?}"
            );
        };
        type_keys(browser, &[]);
        next("1", BLACK);
        write(browser, CONTROL, ",");
        rest(browser);
        // Each choice can be reached with the keys.
        write(browser, &[], "\t\t\t ");
        next("1", LIGHT);
        write(browser, &[], "\t\t\t\t\t ");
        next("1.25", LIGHT);
        write(browser, &[], "\x1b");
        rest(browser);
        let (display, root) = browser.1.connect();
        let window = window_of(&display, root, browser.0.id()).unwrap();
        let pixel = display.get_image(ImageFormat::Z_PIXMAP, window, 300, 500, 1, 1, !0);
        assert_eq!(pixel.unwrap().reply().unwrap().data[..3], [30; 3]);
    });
}

/// A page only gets files once the person lets go of them over a part that wants them. Others are
/// opened.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn files_can_be_dropped_on_pages() {
    const PAGE: &str = r#"<!DOCTYPE html><title>page</title>
        <style>body { margin: 0 } body > * { display: block; height: 25vh; width: 100% }</style>
        <div id="zone"></div><input id="input" type="file"><div id="rest"></div>
        <script>SAY
        let seen = [], number = 0;
        const show = text => { document.title = `${++number}: ${text}`; };
        const look = event => {
            const data = event.dataTransfer, item = data.items[0];
            return `${event instanceof DragEvent && event.isTrusted} ${data.types} ${item?.kind} ` +
                `${data.files.length} ${item?.getAsFile()?.name}`;
        };
        for (const name of ["dragenter", "dragleave", "dragover"]) {
            zone.addEventListener(name, event => {
                event.preventDefault();
                if (seen.at(-1) != name) seen.push(name);
                if (name == "dragenter") seen.push(look(event));
                if (name == "dragleave") show(`left ${seen}`);
            });
        }
        zone.ondrop = async event => {
            event.preventDefault();
            const data = event.dataTransfer, files = [...data.files];
            const last = data.items[1].getAsFile().name;
            const before = look(event);
            await 0;
            const texts = await Promise.all(files.map(file => file.text()));
            show(`dropped ${data.files.length} ${event.clientX} ${before} ${last} ` +
                `${files.map(file => file.name)} ${texts}`);
        };
        input.onchange = async () => show(`chosen ${input.files.length} ${await input.files[0].text()}`);
        // Nobody gets files for this.
        const made = new DragEvent("drop", { dataTransfer: new DataTransfer(), clientX: 3 });
        const taken = document.servoDragFiles(5, 5, true);
        onload = () => setTimeout(() => {
            show(`start ${made.clientX} ${made.isTrusted} ${taken} ${seen.length}`);
            seen = [];
            say("end");
        }, 500);
        </script>"#;
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    say_and_look("dropped-files", pages, |browser| {
        let titles = Titles::new(browser);
        let next = |part: &str| {
            let seen = titles.wait_for(|title| title.contains(part));
            let last = seen.last().filter(|title| title.contains(part));
            last.unwrap_or_else(|| panic!("no {part} in {seen:?}"))
                .clone()
        };
        next("start 3 false");
        let folder = &browser.2;
        let [one, two] = ["one.txt", "two.html"].map(|name| folder.join(name));
        std::fs::write(&one, "first").unwrap();
        std::fs::write(&two, "<title>second</title>").unwrap();
        let files = [&*one, &*two];
        let [bar, zone, input, rest] = [10, 150, 330, 450].map(|y| (300, y));

        drag_files(browser, &files, &[bar, zone, rest], false);
        let left = next("left");
        assert!(
            left.contains("left dragenter,true Files file 0 undefined,dragover,dragleave"),
            "{left}"
        );
        drag_files(browser, &files, &[rest, zone], true);
        let dropped = next("dropped");
        assert!(
            dropped.contains(
                "dropped 0 300 true Files file 2 one.txt two.html \
                 one.txt,two.html first,<title>"
            ),
            "{dropped}"
        );
        drag_files(browser, &[&one], &[input], true);
        next("chosen 1 first");
        // Nothing here wants it, so it's in a new tab.
        drag_files(browser, &[&two], &[rest], true);
        next("second");
    });
}

/// Pages are left while their long scripts are being compiled.
#[test]
#[ignore = "opens a browser window"]
fn pages_can_be_left_while_their_scripts_compile() {
    let large = format!(
        "parent.postMessage('ran', '*'); if (self.never) {{ {} }}",
        "x = x * 3 + 1; ".repeat(100_000)
    );
    let html = "Content-Type: text/html";
    let pages = Box::leak(Box::new([
        (
            "/",
            html,
            r#"<!DOCTYPE html><body><script>SAY
                let ran = 0;
                onmessage = () => ran++;
                // Each script has an address of its own, or it would already be compiled.
                let number = 0;
                const visit = kind => new Promise(done => {
                    const frame = document.createElement("iframe");
                    frame.src = `/frame?${kind}-${number++}`;
                    frame.onload = () => { frame.remove(); done(); };
                    document.body.append(frame);
                });
                onload = async () => {
                    for (const kind of ["now", "async", "defer"]) {
                        await visit(kind);
                        const before = ran;
                        // Somewhere in between, the script has come and isn't compiled yet.
                        for (let time = 0; time < 200; time += 10) {
                            const frame = document.createElement("iframe");
                            frame.src = `/frame?${kind}-${number++}`;
                            document.body.append(frame);
                            setTimeout(() => {
                                if (time % 20) frame.contentWindow.stop();
                                else frame.contentWindow.location = "about:blank";
                            }, time);
                        }
                        await wait(1500);
                        document.querySelectorAll("iframe").forEach(frame => frame.remove());
                        await say(`${kind}-${before > 0}`);
                    }
                    // The page makes these for a frame.
                    const add = source => {
                        const frame = document.createElement("iframe");
                        document.body.append(frame);
                        const script = document.createElement("script");
                        script.src = source;
                        frame.contentDocument.body.append(script);
                        return [frame, script];
                    };
                    const [frame, script] = add("/whose");
                    await new Promise(done => script.onload = done);
                    await say(`whose-${frame.contentWindow.whose === frame.contentWindow}-${self.whose}`);
                    for (let time = 0; time < 200; time += 10) {
                        const [frame] = add(`/large?${number++}`);
                        setTimeout(() => {
                            if (time % 20) frame.contentWindow.stop();
                            else frame.remove();
                        }, time);
                    }
                    await wait(1500);
                    say("end");
                };</script>"#,
        ),
        (
            "/frame",
            html,
            r#"<script>
                const [kind] = location.search.slice(1).split("-");
                document.write(`<script src="/large${location.search}" ${kind}></` + "script>");
            </script>"#,
        ),
        (
            "/whose",
            "Content-Type: text/javascript",
            format!("var whose = self; // {}", "x".repeat(10_000)).leak(),
        ),
        (
            "/large",
            "Content-Type: text/javascript",
            Box::leak(large.into_boxed_str()),
        ),
    ]));
    assert_eq!(
        say_in_order("left-scripts", pages),
        [
            "now-true",
            "async-true",
            "defer-true",
            "whose-true-undefined"
        ]
    );
}

/// Long scripts are compiled beside the page, and still run in their order. This is also right
/// when the page compiles them itself.
#[test]
#[ignore = "opens a browser window"]
fn long_scripts_run_in_their_order() {
    let long = |script: &str| -> &'static str {
        Box::leak(format!("{script}\n/*{}*/", " long ".repeat(20_000)).into_boxed_str())
    };
    let script = "Content-Type: text/javascript";
    let pages = Box::leak(Box::new([
        (
            "/",
            "Content-Type: text/html",
            r#"<!DOCTYPE html><script>SAY
                onerror = (text, url, line) => say(`${text.includes("expected expression") ? "syntax" : text}-line-${line}`);
                onload = () => { say("load"); say("end"); };</script>
                <script src="/deferred" defer></script>
                <script src="/first"></script>
                <script>say(`inline-after-${first}`);</script>
                <script src="/wrong"></script>
                <script src="FAR/wrong"></script>
                <script src="/last"></script><p>"#,
        ),
        (
            "/deferred",
            script,
            long("say(`deferred-after-${last}-${!!document.querySelector('p')}`);"),
        ),
        (
            "/first",
            script,
            long("let first = 1; say(`first-${document.currentScript.src.slice(-5)}`);"),
        ),
        ("/wrong", script, long("say('never');\nlet = ;")),
        (
            "/last",
            script,
            long("let last = 2; say(`last-${document.querySelector('p')}`);"),
        ),
    ]));
    let expected = [
        "first-first",
        "inline-after-1",
        "syntax-line-2",
        "Script%20error.-line-0",
        "last-null",
        "deferred-after-2-true",
        "load",
    ];
    assert_eq!(say_in_order("long-scripts", pages), expected);
}

/// A script that was compiled before is ready sooner, but only for the same origin in a tab of the
/// same site, only with the same text, and only if the page may run it.
#[test]
#[ignore = "opens a browser window"]
fn compiled_scripts_are_kept_apart() {
    const LOAD: &str = r#"<script>SAY
        const load = (src, more) => new Promise(done => {
            const start = performance.now();
            const script = document.createElement("script");
            Object.assign(script, { src, ...more });
            script.onload = () => done(performance.now() - start);
            script.onerror = () => done("refused");
            document.head.append(script);
        });
        const isKept = async (src = "/large") => {
            const times = [await load(src), await load(src)];
            sessionStorage.compiling = times[0];
            return times[0] > 2 * times[1];
        };</script>"#;
    let html = "Content-Type: text/html";
    let page = |rest: &str| -> &'static str { Box::leak(format!("{LOAD}{rest}").into_boxed_str()) };
    // Most of it is in a function, which is only compiled when it is called.
    let large = format!(
        "function late() {{ if (self.never) {{ {} }} }}\nlate();",
        "x = x * 3 + 1; ".repeat(300_000)
    );
    let pages = Box::leak(Box::new([
        (
            "/",
            html,
            page(
                r#"<head></head><script>onload = async () => {
                const versions = [];
                for (const version of [1, 2]) {
                    await say(`;self.version=${version};/*${"long".repeat(5000)}*/`);
                    await load("/heard");
                    versions.push(version === self.version);
                }
                await say(`new-${versions}`);
                await say(`kept-${await isKept()}`);
                await say(`wrong-sum-${await load("/large", { integrity: "sha256-QYlyat4FQbVxdUOfHCd8iQgZKooHZ4ReIrGHRAIz+yw=" })}`);
                const rule = document.createElement("meta");
                rule.httpEquiv = "Content-Security-Policy";
                rule.content = "script-src 'nonce-right'";
                document.head.append(rule);
                await say(`no-nonce-${await load("/large")}`);
                await say(`nonce-${await load("/large", { nonce: "right" }) > 0}`);
                location = "/next";
            };</script>"#,
            ),
        ),
        (
            "/next",
            html,
            page(
                r#"<head></head><script>onload = async () => {
                const time = await load("/large");
                await say(`next-page-${sessionStorage.compiling > 2 * time}`);
                // Only a script that may be read tells its errors.
                const errors = [];
                onerror = text => errors.push(text.includes("secret"));
                for (const crossOrigin of [null, "anonymous", null, "anonymous"])
                    await load("NEAR/throws", { crossOrigin });
                await say(`tells-${errors}`);
                location = "NEAR/neighbor";
            };</script>"#,
            ),
        ),
        (
            "/neighbor",
            html,
            page(
                r#"<head></head><script>onload = async () => {
                await say(`other-origin-first-${await isKept("OWN/large")}`);
                location = "FAR/around";
            };</script>"#,
            ),
        ),
        (
            "/throws",
            "Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: *",
            Box::leak(
                format!("throw new Error('secret');/*{}*/", "long".repeat(5000)).into_boxed_str(),
            ),
        ),
        ("/around", html, r#"<iframe src="OWN/inside"></iframe>"#),
        (
            "/inside",
            html,
            page(
                r#"<script>onload = async () => {
                await say(`other-site-first-${await isKept()}`);
                say("end");
            };</script>"#,
            ),
        ),
        (
            "/large",
            "Content-Type: text/javascript",
            Box::leak(large.into_boxed_str()),
        ),
    ]));
    let mut said = say_in_order("compiled-scripts", pages);
    said.retain(|said| !said.contains("version="));
    let expected = [
        "new-true,true",
        "kept-true",
        "wrong-sum-refused",
        "no-nonce-refused",
        "nonce-true",
        "next-page-true",
        "tells-false,true,false,true",
        "other-origin-first-true",
        "other-site-first-true",
    ];
    assert_eq!(said, expected);
}

/// Their text is far below the limit. The functions, which are compiled later, are far above it.
#[test]
#[ignore = "opens a browser window"]
fn compiled_functions_count_for_the_limit() {
    const PAGES: [&str; 2] = [
        r#"<head></head><script>SAY LOAD
            onload = async () => {
                for (let i = 1; i <= 28; i++) await load(i);
                location = "/next";
            };</script>"#,
        r#"<head></head><script>SAY LOAD
            onload = async () => {
                await wait(100);
                // The quickest of three, because the computer may be busy for a while.
                let [last, unknown, first] = [Infinity, Infinity, Infinity];
                for (let i = 0; i < 3; i++) {
                    last = Math.min(last, await load(28 - i));
                    unknown = Math.min(unknown, await load(29 + i));
                    first = Math.min(first, await load(1 + i));
                }
                // The first ones are nearer to new scripts than to kept ones.
                const right = 2 * last < unknown && first / last > unknown / first;
                await say(right ? "right" : `${last}, ${unknown}, ${first}`);
                say("end");
            };</script>"#,
    ];
    const LOAD: &str = r#"const load = number => new Promise(done => {
            const start = performance.now();
            const script = document.createElement("script");
            script.src = `/script-${number}`;
            script.onload = () => done(performance.now() - start);
            document.head.append(script);
        });"#;
    let [first, next] = PAGES.map(|page| -> &str { Box::leak(page.replace("LOAD", LOAD).into()) });
    let html = "Content-Type: text/html";
    let mut pages = vec![("/", html, first), ("/next", html, next)];
    for i in 1..=31 {
        let names: String = (100_000..137_500)
            .map(|n| format!("x{n}='{i}y{n}';"))
            .collect();
        let script = format!("function late() {{ if (self.never) {{ {names} }} }}\nlate();");
        pages.push((
            Box::leak(format!("/script-{i}").into()),
            "Content-Type: text/javascript",
            Box::leak(script.into()),
        ));
    }
    let said = say_in_order("compiled-functions", Box::leak(pages.into_boxed_slice()));
    assert_eq!(said, ["right"]);
}

/// The second page gets the modules from memory. They must run as if they were new.
#[test]
#[ignore = "opens a browser window"]
fn kept_modules_run_like_new_ones() {
    let html = "Content-Type: text/html";
    let script = "Content-Type: text/javascript";
    let page = |end: &str| -> &'static str {
        let page = r#"<head></head><script>SAY
            const load = (src, type) => new Promise(done => {
                const script = document.createElement("script");
                Object.assign(script, { src, type, onload: done, onerror: () => done("refused") });
                document.head.append(script);
            });
            const errors = [];
            // Any module that waits is reported as undefined.
            onerror = (message, address, line) => message.includes("undefined") || errors.push(line);
            const finished = new Promise(done => self.finish = done);
            onload = async () => {
                await load("/main.js", "module");
                const result = await finished;
                await load("/broken.js", "module");
                await load("/both.js", "");
                await load("/both.js", "module");
                await say([result, errors, both].join());
                // The quickest of three, because the computer may be busy for a while.
                const times = [];
                for (const name of ["/large-1.js", "/large-2.js", "/large-3.js"]) {
                    const start = performance.now();
                    await import(name);
                    times.push(performance.now() - start);
                }
                const time = Math.min(...times);"#;
        Box::leak(format!("{page}{end}}};</script>").into_boxed_str())
    };
    let large: &str = Box::leak(
        format!(
            "function late() {{ if (self.never) {{ {} }} }}\nlate();",
            "self.x = self.x * 3 + 1; ".repeat(200_000)
        )
        .into_boxed_str(),
    );
    let both = format!(
        "(self.both ??= []).push(typeof this);/*{}*/",
        "long".repeat(5000)
    );
    let pages = Box::leak(Box::new([
        (
            "/",
            html,
            page(r#"sessionStorage.time = time; location = "/next";"#),
        ),
        (
            "/next",
            html,
            page(
                r#"const first = Number(sessionStorage.time);
                await say(first > 2 * time ? "kept" : `new ${first}, kept ${time}`);
                say("end");"#,
            ),
        ),
        (
            "/main.js",
            script,
            r#"import add, { count } from "./part.js";
            const before = count;
            add();
            const late = await new Promise(done => setTimeout(done, 20, "late"));
            const address = new URL(import.meta.url).pathname;
            finish([before, count, late, address, import.meta.resolve("./x").endsWith("/x")]);"#,
        ),
        (
            "/part.js",
            script,
            "export let count = 0; export default () => { count++; };",
        ),
        ("/broken.js", script, "self.never = true;\nlet = = 1;"),
        ("/both.js", script, Box::leak(both.into_boxed_str())),
        ("/large-1.js", script, large),
        ("/large-2.js", script, large),
        ("/large-3.js", script, large),
    ]));
    let ran = "0,1,late,/main.js,true,2,object,undefined";
    assert_eq!(say_in_order("kept-modules", pages), [ran, ran, "kept"]);
}

/// A page that has its style sheets is drawn before more scripts run.
#[test]
#[ignore = "opens a browser window"]
fn a_page_is_drawn_as_soon_as_it_has_its_style_sheets() {
    const LOADS: usize = 5;
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let mut pages = vec![];
    for load in 0..LOADS {
        let next = match load + 1 {
            LOADS => "say('end')".to_owned(),
            next => format!("location = '/{next}'"),
        };
        let page = format!(
            r#"<!DOCTYPE html><script>SAY
            let tasks = 0, before, drawn = false;
            const {{ port1, port2 }} = new MessageChannel();
            port1.onmessage = () => {{
                tasks++;
                const start = performance.now();
                while (performance.now() < start + 1);
                if (!drawn) port2.postMessage("");
            }};
            port2.postMessage("");
            requestAnimationFrame(async () => {{
                drawn = true;
                await say(tasks - (before ?? tasks) < 4 ? "at-once" : "late");
                {next};
            }});
            </script><link rel="stylesheet" href="/slow{load}.css" onload="before = tasks"><p>Text"#
        );
        let path = leak(format!("/{load}"));
        let path = if load == 0 { "/" } else { path };
        pages.push((path, "Content-Type: text/html", leak(page)));
        let sheet = leak(format!("/slow{load}.css"));
        pages.push((sheet, "Content-Type: text/css", "p { color: green }"));
    }
    let said = say_in_order("drawn-at-once", pages.leak());
    assert_eq!(said, ["at-once"; LOADS]);
}

/// Everything that comes while a page is busy waits together, as it does if all is in the cache.
#[test]
#[ignore = "opens a browser window"]
fn a_page_is_drawn_before_the_scripts_that_wait() {
    const SCRIPTS: usize = 30;
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let scripts: String = (0..SCRIPTS)
        .map(|i| format!("<script async src='/{i}.js'></script>"))
        .collect();
    let page = format!(
        r#"<!DOCTYPE html><script>SAY
        let ran = 0, before;
        const {{ port1, port2 }} = new MessageChannel();
        const busy = time => {{
            const start = performance.now();
            while (performance.now() < start + time);
        }};
        // The style sheet is ready while the scripts run, and their messages wait behind it.
        port1.onmessage = () => {{ ran++; busy(1); }};
        requestAnimationFrame(async () => {{
            const between = ran - (before ?? ran);
            await say(between < 4 ? "before" : `after-${{between}}`);
            say("end");
        }});
        setTimeout(() => busy(1000));
        </script><link rel="stylesheet" href="/sheet.css" onload="before = ran">{scripts}<body><p>Text"#
    );
    let mut pages = vec![
        ("/", "Content-Type: text/html", leak(page)),
        ("/sheet.css", "Content-Type: text/css", "p { color: green }"),
    ];
    pages.extend((0..SCRIPTS).map(|i| {
        let path = leak(format!("/{i}.js"));
        (
            path,
            "Content-Type: text/javascript",
            "busy(5); port2.postMessage('');",
        )
    }));
    assert_eq!(
        say_in_order("drawn-before-scripts", pages.leak()),
        ["before"]
    );
}

#[test]
#[ignore = "opens a browser window"]
fn short_timers_are_not_late() {
    let pages = &[
        (
            "/",
            "Content-Type: text/html",
            r#"<!DOCTYPE html><body><script src="/measure"></script><script>SAY
            onload = async () => {
                await wait(1000);
                await say(await measure());
                const worker = new Worker("/measure");
                await say(await new Promise(done => worker.onmessage = event => done(event.data)));
                say("end");
            };
            </script>"#,
        ),
        (
            "/measure",
            "Content-Type: text/javascript",
            r#"async function measure() {
                const { port1, port2 } = new MessageChannel(), times = [];
                for (let i = 0; i < 50; i++) {
                    // A timer that another timer starts can last longer.
                    await new Promise(done => { port1.onmessage = done; port2.postMessage(""); });
                    const start = performance.now();
                    await new Promise(done => setTimeout(done, 2));
                    times.push(performance.now() - start);
                }
                const middle = times.sort((a, b) => a - b)[25];
                return middle < 2 ? `early-${middle}` : middle < 6 ? "on-time" : `late-${middle}`;
            }
            if (!self.document) measure().then(postMessage);"#,
        ),
    ];
    assert_eq!(say_in_order("short-timers", pages), ["on-time", "on-time"]);
}

/// The page moves something outside of the view first, and then in it.
#[test]
#[ignore = "opens a browser window"]
fn frames_without_a_change_are_not_drawn() {
    const PAGE: &str = "data:text/html,<style>
        @keyframes turn { to { transform: rotate(1turn) } }
        div { position: absolute; top: -500px; width: 50px; height: 50px; background: red; animation: turn 1s linear infinite }
        </style><div></div><script>
        requestAnimationFrame(function step() { requestAnimationFrame(step); });
        setTimeout(() => document.querySelector('div').style.top = '99px', 6000);
        </script>";
    let temporary = temporary_folder("unchanged-frames");
    let mut command = Browser::command(PAGE, &temporary);
    let mut browser = Browser::start(command.env("RUST_LOG", "paint=debug"));
    let errors = BufReader::new(browser.0.stderr.take().unwrap());
    let (sender, times) = channel();
    std::thread::spawn(move || {
        for line in errors.lines().map_while(Result::ok) {
            if line.contains("Drawing the window") {
                let _ = sender.send(Instant::now());
            }
        }
    });
    let end = Instant::now() + Duration::from_secs(20);
    let mut drawings = Vec::new();
    while let Ok(time) = times.recv_timeout(end.saturating_duration_since(Instant::now())) {
        drawings.push(time);
        let second = Duration::from_secs(1);
        let in_last_second = drawings.iter().filter(|time| time.elapsed() < second);
        let has_waited = |pair: &[Instant]| pair[1] - pair[0] > 2 * second;
        if drawings.windows(2).any(has_waited) && in_last_second.count() > 20 {
            return;
        }
    }
    panic!("{} drawings, never 2 s without one", drawings.len());
}

/// Scrolling draws the window again, although the frames of the box outside of the view had no change.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_stays_after_frames_without_a_change() {
    let pages = &[(
        "/",
        "Content-Type: text/html",
        r#"<!DOCTYPE html><style>
        @keyframes turn { to { transform: rotate(1turn) } }
        body { background: red; height: 3000px }
        div { position: absolute; top: -500px; width: 50px; height: 50px; background: blue;
            animation: turn 1s linear infinite }
        </style><div></div>Text<script>SAY
        onload = async () => {
            await wait(2000);
            scrollTo(0, 20);
            await wait(500);
            say("end");
        };
        </script>"#,
    )];
    say_and_look("stays", pages, |browser| wait_for_color(browser, RED));
}

#[test]
#[ignore = "opens a browser window"]
fn fonts_load_when_a_letter_needs_them() {
    // The first address of each font only says that it was asked for. The A of the second one is
    // 0.6 times as wide as its size, and a full rectangle.
    let said = say_in_order(
        "fonts",
        &[(
            "/",
            "Content-Type: text/html",
            concat!(
                r#"<!DOCTYPE html><body style="font: 100px serif">
                <span style="font-family: used, serif">A</span><span style="font-family: late, serif">A</span>
                <script>SAY
                const FONT = "data:font/ttf;base64,"#,
                include_str!("font_a.txt"),
                r#"";
                const add = (...faces) => {
                    const style = document.createElement("style");
                    style.textContent = faces.map(([family, name, more = ""]) =>
                        `@font-face { font-family: ${family}; src: url(/early-${name}), url(${FONT}); ${more} }`).join("");
                    document.head.append(style);
                };
                add(["used", "used"], ["used", "bold", "font-weight: 700"], ["unused", "unused"],
                    ["used", "greek", "unicode-range: U+370-3FF"], ["canvas", "canvas"]);
                const [used, late] = document.querySelectorAll("span");
                const width = async element => {
                    await wait(700);
                    await say(element.getBoundingClientRect().width);
                };
                onload = async () => {
                    await document.fonts.ready;
                    await say("ready-" + used.getBoundingClientRect().width);
                    add(["late", "late"]);
                    await document.fonts.ready;
                    await say(late.getBoundingClientRect().width);
                    used.style.fontWeight = 700;
                    await document.fonts.ready;
                    await say("bold-" + used.getBoundingClientRect().width);
                    late.textContent = "\u03b1";
                    late.style.fontFamily = "used, serif";
                    await wait(700);
                    // The other font of a family steps in for one that can't load.
                    add(["half", "half-bold", "font-weight: 700"]);
                    document.styleSheets[0].insertRule("@font-face { font-family: half; src: url(/early-half) }");
                    late.textContent = "A";
                    late.style.fontFamily = "half, serif";
                    await width(late);
                    // The first address can't be read.
                    document.styleSheets[0].insertRule(
                        `@font-face { font-family: broken; src: url("https://"), url(${FONT}) }`);
                    late.style.fontFamily = "broken, serif";
                    await document.fonts.ready;
                    await say("broken-" + late.getBoundingClientRect().width);
                    const context = document.createElement("canvas").getContext("2d");
                    context.font = "100px canvas";
                    context.fillText("A", 0, 0);
                    await wait(700);
                    await say(context.measureText("A").width);
                    say("end");
                };</script>"#
            ),
        )],
    );
    let expected = [
        "early-used from ",
        "ready-60",
        "early-late from ",
        "60",
        "early-bold from ",
        "bold-60",
        "early-greek from ",
        "early-half from ",
        "early-half-bold from ",
        "60",
        "broken-60",
        "early-canvas from ",
        "60",
    ];
    assert_eq!(said, expected);
}

/// Only drawings name these fonts, and the second one comes after its drawing. Their A is a full
/// rectangle, and that of other fonts is empty at the place that the test looks at. Both drawings
/// keep their text while fonts come and colors change.
#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn the_text_of_drawings_gets_its_font() {
    const PAGE: &str = concat!(
        r#"<!DOCTYPE html><style>body { margin: 0 } svg { display: block }
        @font-face { font-family: drawn; src: url("data:font/ttf;base64,"#,
        include_str!("font_a.txt"),
        r#"") }</style>
        <svg width="800" height="300"><text x="60" y="1516" fill="red" font-size="2000"
            font-family="drawn, serif">A</text></svg>
        <svg width="800" height="300"><text id="second" x="60" y="1316" fill="blue"
            font-size="2000" font-family="late, serif">A</text></svg><script>SAY
            onload = async () => {
                await wait(700);
                second.setAttribute("fill", "lime");
                await wait(700);
                document.styleSheets[0].insertRule(
                    document.styleSheets[0].cssRules[2].cssText.replace("drawn", "late"));
                await wait(700);
                say("end");
            };</script>"#
    );
    let pages = &[("/", "Content-Type: text/html", PAGE)];
    say_and_look("drawn-font", pages, |browser| {
        wait_for_color(browser, RED);
        assert_eq!(color_at(browser, 300, 450), LIME);
    });
}

/// A picture that may wait loads near the view, also in a frame of another site, or without `lazy`. None
/// of them holds up the page.
#[test]
#[ignore = "opens a browser window"]
fn lazy_pictures_load_when_they_come_near() {
    const PICTURE: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='7' height='7'/>";
    let said = say_in_order(
        "lazy",
        &[
            (
                "/",
                "Content-Type: text/html",
                r#"<body><img loading="lazy" src="/p?view"><img src="/p?plain" style="display: none">
                <iframe src="FAR/frame"></iframe><iframe src="/frame"></iframe>
                <img loading="lazy" src="/p?hidden" style="display: none">
                <div style="height: 9000px"></div>
                <img loading="lazy" src="/p?far"><img loading="lazy" src="/p?eager">
                <img loading="lazy" src="/p?old"><img loading="lazy" srcset="/p?set 1x">
                <img loading="lazy" src="/p?near" style="position: absolute; top: calc(100vh + 300px)">
                <img loading="lazy" src="/slow?slow" style="position: absolute; top: 0">
                <script>SAY
                const all = [...document.images];
                const loaded = () => all.filter(image => image.complete && image.naturalWidth === 7)
                    .map(image => image.currentSrc.split("?")[1]).join("-");
                const frames = [];
                onmessage = ({ data }) => frames.push(data);
                onload = async () => {
                    await say(all.at(-1).complete);
                    while (frames.length < 2) await wait(50);
                    await wait(1500);
                    await say(loaded());
                    await say(frames.join("-"));
                    all[4].loading = "eager";
                    all[5].src = "/p?new";
                    const alone = new Image();
                    alone.loading = "lazy";
                    alone.src = "/p?alone";
                    all.push(alone);
                    await wait(500);
                    await say(loaded());
                    document.body.append(alone);
                    scrollTo(0, 1e6);
                    await wait(1000);
                    await say(loaded());
                    say("end");
                };</script>"#,
            ),
            (
                "/frame",
                "Content-Type: text/html",
                r#"<img loading="lazy" src="/p?frame" onload="parent.postMessage(this.naturalWidth, '*')">"#,
            ),
            ("/p", "Content-Type: image/svg+xml", PICTURE),
            ("/slow", "Content-Type: image/svg+xml", PICTURE),
        ],
    );
    let expected = [
        "false",
        "view-plain-near-slow",
        "7-7",
        "view-plain-eager-near-slow",
        "view-plain-far-eager-new-set-near-slow-alone",
    ];
    assert_eq!(said, expected);
}
