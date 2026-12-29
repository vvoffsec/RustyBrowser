//! Opens a real page in the browser and lets the page report what works.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(target_os = "linux")]
use x11rb::connection::Connection;
#[cfg(target_os = "linux")]
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

/// Uses fonts, compiled JavaScript, time zones, cookies, storage, an image from another site and
/// messages, then reports to the server it came from.
///
/// The page sends a port to its frame, which is from another site and so in another process. The
/// frame sends another port back through that one, and both sides use it.
const PAGE: &str = r#"<!DOCTYPE html>
<span id="narrow">iiiiiiiiii</span><br><span id="wide">WWWWWWWWWW</span>
<script>
const width = id => document.getElementById(id).getBoundingClientRect().width;
let sum = 0;
for (let i = 0; i < 3e6; i++) sum = (sum + i * 7) % 1000003;
document.cookie = "name=value";
localStorage.setItem("name", "value");
const image = new Image();
const loaded = new Promise(done => image.onload = image.onerror = done);
image.src = "http://OTHER_SITE/image.svg";
const ports = new Promise(done => onmessage = ({ data, origin, source, ports: [port] }) => {
    const channel = new MessageChannel();
    if (data === "ready") {
        source.postMessage("port", origin, [channel.port2]);
        channel.port1.onmessage = ({ ports: [inner] }) => {
            inner.onmessage = ({ data }) => done(origin === "http://OTHER_SITE" && data === "back");
            inner.postMessage("there");
        };
    } else {
        channel.port1.onmessage = ({ data }) => {
            channel.port1.postMessage("back");
            done(origin === "http://OTHER_SITE" && data === "there");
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
try { document.cookie = "a=b"; cookies = document.cookie.includes("a=b"); } catch {}
parent.postMessage(location.search.slice(1) + "-" + cookies, "*");
</script>"#;

/// Replaces itself with the result of a script.
const SCRIPT: &str = r#"<body><script>
onload = () => location = "javascript:'<body onload=parent.postMessage(\"script\",\"*\")>'";
</script>"#;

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

/// What [`PAGE`] reports when everything works.
const GOOD: &str = "fonts=true&script=true&time_zone=true&cookies=true&storage=true&image=true\
     &ports=true&broadcast=true";

struct Browser(Child);

impl Browser {
    fn open(address: &str, temporary: &Path) -> Self {
        Self::start(&mut Self::command(address, temporary))
    }

    fn command(address: &str, temporary: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustybrowser"));
        command
            .arg(address)
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, temporary)))
            .stderr(Stdio::piped());
        command
    }

    fn start(command: &mut Command) -> Self {
        Self(command.spawn().unwrap())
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

impl Drop for Browser {
    fn drop(&mut self) {
        // Content processes notice that the browser is gone, and end too.
        let _ = self.0.kill();
        let _ = self.0.wait();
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
    assert_eq!(crashes.iter().count(), 1);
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
    assert_eq!(crashes.iter().count(), 0, "it crashed again");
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
    assert_eq!(crashes.iter().count(), 1);
    assert!(!still_there.success(), "the process was still there");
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
fn files_to_save_do_not_run_as_pages() {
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
        "first cross-site",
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

#[test]
#[ignore = "opens a browser window"]
#[cfg(target_os = "linux")]
fn a_page_title_is_cleaned_before_it_reaches_the_system() {
    let (port, reports) = serve();
    let temporary = temporary_folder("title");
    let address = format!("http://localhost:{port}/odd_title");
    let mut browser =
        Browser::start(Browser::command(&address, &temporary).env_remove("WAYLAND_DISPLAY"));
    let titles = Titles::new(browser.0.id());
    let opened = reports.recv_timeout(Duration::from_secs(120));
    let title = titles.wait_for(|title| title.contains("xxx"));
    let ended = browser.0.try_wait().unwrap();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);
    assert_eq!(ended, None, "the title ended the browser");
    assert!(opened.is_ok(), "the page didn't open");
    let title = title.last().unwrap();
    let start = format!("[localhost:{port}, not secure] (127.0.0.1) a b (31mc xxx");
    assert!(title.starts_with(&start), "{title}");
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
    assert!(!has(&titles, "127.0.0.1", "first words"), "{titles:?}");
}

/// Opens a page, and collects the window's titles until one has the last words. Also returns the
/// port of the server.
#[cfg(target_os = "linux")]
fn titles_of(path: &str, last_words: &str) -> (u16, Vec<String>) {
    let (port, _reports) = serve();
    let temporary = temporary_folder(&path[1..]);
    let address = format!("http://localhost:{port}{path}");
    let browser =
        Browser::start(Browser::command(&address, &temporary).env_remove("WAYLAND_DISPLAY"));
    let titles = Titles::new(browser.0.id()).wait_for(|title| title.contains(last_words));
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
    let children = Command::new("pgrep")
        .args(["-P", &browser.0.id().to_string()])
        .output()
        .unwrap();
    let children = String::from_utf8(children.stdout).unwrap();
    let details: Vec<_> = children
        .lines()
        .map(|id| {
            let link = |name: &str| std::fs::read_link(format!("/proc/{id}/{name}")).unwrap();
            let log = std::fs::read_link(format!("/proc/{}/fd/2", browser.0.id())).unwrap();
            let environment = std::fs::read(format!("/proc/{id}/environ")).unwrap();
            (
                [link("fd/0"), link("fd/1")],
                link("fd/2") == log,
                String::from_utf8_lossy(&environment).contains("PROBE_SECRET"),
            )
        })
        .collect();
    // A stopped process can't do anything itself to end.
    for id in children.lines() {
        assert!(send("-STOP", id));
    }
    browser.0.kill().unwrap();
    browser.0.wait().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let still_there: Vec<_> = children.lines().filter(|id| send("-KILL", id)).collect();
    drop(browser);
    let _ = std::fs::remove_dir_all(&temporary);

    assert!(opened.is_ok(), "the page didn't open");
    assert!(!details.is_empty(), "there was no page process");
    for (input_and_output, has_log, has_secret) in details {
        assert_eq!(
            input_and_output,
            ["/dev/null", "/dev/null"].map(PathBuf::from)
        );
        assert!(!has_log, "it can change the log of the browser");
        assert!(!has_secret, "it can see the environment of the browser");
    }
    assert!(still_there.is_empty(), "{still_there:?} didn't end");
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

/// Collects the titles that a program's window has, one after the other.
#[cfg(target_os = "linux")]
struct Titles(Receiver<String>);

#[cfg(target_os = "linux")]
impl Titles {
    fn new(process: u32) -> Self {
        let (sender, titles) = channel();
        std::thread::spawn(move || {
            let (display, screen) = x11rb::connect(None).unwrap();
            let root = display.setup().roots[screen].root;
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
fn title_of_window(display: &impl Connection, root: u32, process: u32) -> Option<String> {
    let atom = |name: &[u8]| {
        let reply = display.intern_atom(false, name).ok()?.reply().ok()?;
        Some(reply.atom)
    };
    let (process_id, name) = (atom(b"_NET_WM_PID")?, atom(b"_NET_WM_NAME")?);
    let property = |window, name| {
        let request = display.get_property(false, window, name, AtomEnum::ANY, 0, 10_000);
        request.ok()?.reply().ok()
    };
    let windows = display.query_tree(root).ok()?.reply().ok()?.children;
    let window = windows.into_iter().find(|window| {
        property(*window, process_id).and_then(|id| id.value32()?.next()) == Some(process)
    })?;
    String::from_utf8(property(window, name)?.value).ok()
}

/// What the server of [`follow_steps`] answers when a page is asked for.
#[derive(Clone, Copy)]
enum Step {
    /// A page that runs this once it has loaded.
    Page(&'static str),
    /// Sends the browser on to another address.
    Moved(&'static str),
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
    let servers = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap());
    let [first, other] = [0, 1].map(|i| servers[i].local_addr().unwrap().port());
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
    for server in servers {
        let (steps, sender) = (steps.clone(), sender.clone());
        let with_origins = with_origins.clone();
        std::thread::spawn(move || {
            for connection in server.incoming() {
                let (steps, sender) = (steps.clone(), sender.clone());
                let with_origins = with_origins.clone();
                std::thread::spawn(move || {
                    let mut connection = connection.unwrap();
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
                                match steps.remove(0) {
                                    (number, Step::Page(script)) => {
                                        body = STEP
                                            .replace("NUMBER", &number.to_string())
                                            .replace("SCRIPT", script)
                                            .replace("CRASH", CRASH);
                                    }
                                    (_, Step::Moved(to)) => {
                                        status = format!("302 Found\r\nLocation: {to}");
                                    }
                                }
                            }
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
const SAY_AND_GO_BACK: Step = Step::Page("await say(); history.back(); await wait(60000); say();");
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
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, reports) = channel();
    std::thread::spawn(move || {
        for connection in server.incoming() {
            let sender = sender.clone();
            std::thread::spawn(move || answer(connection.unwrap(), port, &sender));
        }
    });
    (port, reports)
}

fn temporary_folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("rustybrowser-{}-{name}", std::process::id()));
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
    if path == "/around_stopped" {
        body = PAGE_AROUND_STOPPED.replace("OTHER_SITE", &other_site);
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
    if path == "/kept" {
        body = format!("<body><script>{KEPT_BY_THE_BROWSER}</script>");
    }
    if path == "/crash" {
        body = format!("<body><script>{report}.then(() => {{ {CRASH} }})</script>");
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
            "HTTP/1.1 200 OK\r\nSet-Cookie: by_cookie=a; SameSite=None\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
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
