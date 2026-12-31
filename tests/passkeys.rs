//! Shows with the real browser and the real vault that a page can make a passkey and sign in with it.
//! The vault has to be built as `programs` says:
//!
//!     cargo test --test passkeys -- --ignored

// Only there can a test press buttons without disturbing anybody.
#![cfg(target_os = "linux")]

#[allow(dead_code, reason = "the other tests need more of it")]
mod programs;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, ML_DSA_65, UnparsedPublicKey};
use base64::Engine as _;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use serde_json::Value;

use programs::{Browser, Computer, LONG, PASSWORD, Person, repeat_until};

/// Each button does one thing with passkeys and sends what came of it, after the name of the button.
const PAGE: &str = r#"<!DOCTYPE html><style>* { margin: 0 } button {
    position: absolute; left: 0; width: 400px; height: 50px }</style><script>
const send = (name, what) => fetch("/" + name, { method: "POST", body: JSON.stringify(what) });
const challenge = Uint8Array.of(1, 2, 251, 255);
const make = (number, more) => navigator.credentials.create({ publicKey: {
    rp: { name: "Test" }, user: { id: Uint8Array.of(number), name: "somebody", displayName: "Some Body" },
    challenge, ...more } });
const use = more => navigator.credentials.get({ publicKey: { challenge, ...more } });
const es256 = [{ type: "public-key", alg: -257 }, { type: "public-key", alg: -7 }];
let last;
const buttons = {
    create: () => make(1, { pubKeyCredParams: es256, extensions: { credProps: true } }),
    use: () => use({ rpId: "localhost" }),
    again: () => make(2, { pubKeyCredParams: es256,
        excludeCredentials: [{ type: "public-key", id: last.rawId }] }),
    quantum: () => make(3, { pubKeyCredParams: [...es256, { type: "public-key", alg: -49 }] }),
    unknown: () => use({ allowCredentials: [{ type: "public-key", id: Uint8Array.of(1) }] }),
    carried: () => make(4, { pubKeyCredParams: es256,
        authenticatorSelection: { authenticatorAttachment: "cross-platform" } }),
    later: () => new Promise(done => setTimeout(done, 1000)).then(() => use()),
    empty: () => Promise.reject({ name: "" }),
    // Fails with all that the page has noticed: first there is a passkey, then none.
    noticed: () => {
        const noticed = new Set;
        let closed = 0;
        for (const type of ["mousemove", "mouseout", "mousedown", "mouseup", "wheel", "scroll", "keydown",
            "keyup", "blur", "focus", "visibilitychange", "resize"])
            setTimeout(() => addEventListener(type, () => noticed.add(type), true), 500);
        setTimeout(() => { alert(); closed = performance.now() }, 4000);
        const allowCredentials = [{ type: "public-key", id: Uint8Array.of(1) }];
        const asked = use(uses++ ? { allowCredentials } : {});
        return asked.catch(() => {}).then(() => {
            if (!closed) noticed.add("no question");
            if (performance.now() - closed > 500) noticed.add("late");
            throw { name: [...noticed].join() };
        });
    },
    // The same for the page after this one.
    left: () => {
        const allowCredentials = [{ type: "public-key", id: Uint8Array.of(1) }];
        use(sessionStorage.left ? { allowCredentials } : {}).catch(() => {});
        sessionStorage.left = true;
        setTimeout(() => location = "/next", 150);
        return new Promise(() => {});
    },
};
let uses = 0;
Object.entries(buttons).forEach(([name, act], place) => {
    const button = document.createElement("button");
    // The last one has room in another column.
    button.style.top = (place > 8 ? 2 : place) * 60 + "px";
    if (place > 8) button.style.left = "450px";
    button.textContent = name;
    button.onclick = () => {
        act().then(key => {
            if (name !== "use") last = key;
            return send(name, { ...key.toJSON(),
                same: key.rawId === key.rawId && key.response.clientDataJSON.byteLength,
                kinds: [key, key.response].map(it => Object.prototype.toString.call(it)) });
        }, error => send(name, error.name));
    };
    document.addEventListener("DOMContentLoaded", () => document.body.append(button));
});
document.onclick = event => event.target.matches("button") || send("click", 1);
const name = promise => promise.then(() => "worked", error => error.name);
(async () => {
    const stopped = new AbortController();
    stopped.abort(new TypeError());
    const json = { challenge: "AQL7_w", rp: { name: "Test" }, pubKeyCredParams: [],
        user: { id: "AQ", name: "a", displayName: "b" }, excludeCredentials: [{ type: "public-key", id: "_w" }] };
    const parsed = PublicKeyCredential.parseCreationOptionsFromJSON(json);
    let wrong;
    try { PublicKeyCredential.parseRequestOptionsFromJSON({ challenge: "+/==" }) }
    catch (error) { wrong = error.name }
    send("alone", {
        noClick: await name(use({})),
        otherSite: await name(use({ rpId: "example.com" })),
        noUser: await name(navigator.credentials.create({ publicKey: { rp: { name: "" }, challenge,
            user: { id: new Uint8Array, name: "", displayName: "" }, pubKeyCredParams: [] } })),
        password: await name(navigator.credentials.get({ password: true })),
        inField: await name(navigator.credentials.get({ mediation: "conditional", publicKey: { challenge } })),
        cancelled: await name(navigator.credentials.get({ signal: stopped.signal, publicKey: { challenge } })),
        inFieldWorks: await PublicKeyCredential.isConditionalMediationAvailable(),
        here: await PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable(),
        can: (await PublicKeyCredential.getClientCapabilities()).passkeyPlatformAuthenticator,
        passwords: typeof PasswordCredential,
        parsed: [parsed.challenge, parsed.user.id, parsed.excludeCredentials[0].id]
            .map(it => [...new Uint8Array(it)]),
        wrong,
    });
})();
</script><body>"#;

/// Says what it has noticed four seconds after it opened. Goes back at the next move of the mouse.
const NEXT: &str = r#"<!DOCTYPE html><style>* { margin: 0 }</style><body style="height: 2000px"><script>
const noticed = new Set;
const send = (name, what) => fetch(name, { method: "POST", body: JSON.stringify(what) });
for (const type of ["mousemove", "mouseout", "mousedown", "wheel", "scroll", "keydown", "blur"])
    addEventListener(type, () => noticed.add(type), true);
setTimeout(async () => {
    await send("noticed_next", [...noticed].join());
    onmousemove = async () => {
        onmousemove = null;
        await send("moved", 1);
        history.back();
    };
}, 4000);
</script>"#;

/// In the page, but from another server on the same website.
const FRAME: &str = r#"<!DOCTYPE html><style>* { margin: 0 }</style>
<button style="width: 400px; height: 50px">frame</button><script>
document.querySelector("button").onclick = () => {
    const send = what => fetch("/frame", { method: "POST", body: JSON.stringify(what) });
    navigator.credentials.get({ publicKey: { challenge: new Uint8Array(1) } })
        .then(() => send("worked"), error => send(error.name));
};
</script>"#;

/// Where a button is on the screen. There is no window manager, so the window is in its corner, and the
/// bar is 84 high.
fn button(place: i16) -> (i16, i16) {
    (100, 84 + 60 * place + 25)
}

/// Tells the path of each request, and what was sent with it.
fn serve(page: String) -> (u16, Receiver<(String, Value)>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (sender, seen) = channel();
    thread::spawn(move || {
        for connection in server.incoming() {
            let (sender, page) = (sender.clone(), page.clone());
            thread::spawn(move || answer(connection.unwrap(), &page, &sender));
        }
    });
    (port, seen)
}

fn answer(mut connection: TcpStream, page: &str, seen: &Sender<(String, Value)>) {
    let mut reader = BufReader::new(connection.try_clone().unwrap());
    let head: Vec<_> = (reader.by_ref().lines())
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    // Browsers may open a connection and not use it.
    let Some(path) = head.first().and_then(|line| line.split(' ').nth(1)) else {
        return;
    };
    let length = head.iter().find_map(|line| {
        let (name, value) = line.split_once(": ")?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.parse().unwrap())
    });
    let mut body = Vec::new();
    let _ = reader.take(length.unwrap_or(0)).read_to_end(&mut body);
    if let Ok(said) = serde_json::from_slice(&body) {
        let _ = seen.send((path[1..].into(), said));
    }
    let page = match path {
        "/" => page,
        "/next" => NEXT,
        _ => "",
    };
    let _ = write!(
        connection,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

fn bytes(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap_or_else(|| panic!("no text: {value}"));
    BASE64_URL_SAFE_NO_PAD.decode(text).unwrap()
}

#[test]
#[ignore = "opens a browser window"]
fn a_page_makes_passkeys_and_signs_in_with_them() {
    let computer = Computer::new();
    let (frame_port, frame_seen) = serve(FRAME.into());
    let frame = format!(
        r#"<iframe src="http://localhost:{frame_port}/" style="position: absolute; top: 0; left: 450px;
            width: 400px; height: 50px; border: 0"></iframe>"#
    );
    let (port, seen) = serve(format!("{PAGE}{frame}"));
    let wait_for = |wanted: &str| {
        let mut all = std::iter::repeat_with(|| seen.recv_timeout(LONG).expect("no page works"));
        all.find(|(name, _)| name == wanted).unwrap().1
    };
    let browser = Browser::open(&computer, &format!("http://localhost:{port}/"));
    let alone = wait_for("alone");
    let person = Person::at(&browser);
    for (name, expected) in [
        ("noClick", "NotAllowedError"),
        ("otherSite", "SecurityError"),
        ("noUser", "TypeError"),
        ("password", "NotSupportedError"),
        ("inField", "TypeError"),
        ("cancelled", "TypeError"),
        ("passwords", "undefined"),
        ("wrong", "EncodingError"),
    ] {
        assert_eq!(alone[name], expected, "{name}");
    }
    assert_eq!(
        [&alone["inFieldWorks"], &alone["here"], &alone["can"]],
        [false, true, true]
    );
    assert_eq!(
        alone["parsed"],
        serde_json::json!([[1, 2, 251, 255], [1], [255]])
    );

    // A click does nothing before the page is drawn. This is below all buttons.
    repeat_until(|pause| {
        person.click(button(7));
        seen.recv_timeout(pause).ok()
    });
    let press = |place| person.click(button(place));
    let origin = format!("http://localhost:{port}");
    let check_client_data = |key: &Value, kind: &str| {
        let client_data = bytes(&key["response"]["clientDataJSON"]);
        let expected = format!(
            r#"{{"type":"webauthn.{kind}","challenge":"AQL7_w","origin":"{origin}","crossOrigin":false}}"#
        );
        assert_eq!(String::from_utf8(client_data.clone()).unwrap(), expected);
        client_data
    };

    press(0);
    let created = wait_for("create");
    assert!(created["id"].is_string(), "{created}");
    check_client_data(&created, "create");
    let response = &created["response"];
    assert_eq!(response["publicKeyAlgorithm"], -7);
    assert_eq!(created["clientExtensionResults"]["credProps"]["rk"], true);
    assert_eq!(
        created["kinds"],
        serde_json::json!([
            "[object PublicKeyCredential]",
            "[object AuthenticatorAttestationResponse]"
        ])
    );
    let public_key = bytes(&response["publicKey"]);
    let data = bytes(&response["authenticatorData"]);
    assert_eq!(data[..32], *digest(&SHA256, b"localhost").as_ref());

    press(1);
    let used = wait_for("use");
    assert_eq!(used["id"], created["id"]);
    assert_eq!(bytes(&used["response"]["userHandle"]), [1]);
    // What was signed, and the signature.
    let signed = |used: &Value| {
        let hash = digest(&SHA256, &check_client_data(used, "get"));
        let response = &used["response"];
        let data = bytes(&response["authenticatorData"]);
        let signature = bytes(&response["signature"]);
        ([&*data, hash.as_ref()].concat(), signature)
    };
    let (text, signature) = signed(&used);
    // The key itself is at the end of the public key.
    let point = &public_key[public_key.len() - 65..];
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point)
        .verify(&text, &signature)
        .unwrap();

    press(2);
    assert_eq!(wait_for("again"), "InvalidStateError");

    // The website can choose an algorithm that quantum computers don't break, and gets it even if it
    // names that one last.
    press(3);
    let quantum = wait_for("quantum");
    assert_eq!(quantum["response"]["publicKeyAlgorithm"], -49);
    // There are two now, and the test's person takes the newest.
    press(1);
    let used = wait_for("use");
    assert_eq!(used["id"], quantum["id"]);
    let (text, signature) = signed(&used);
    let public_key = bytes(&quantum["response"]["publicKey"]);
    let own = &public_key[public_key.len() - 1952..];
    UnparsedPublicKey::new(&ML_DSA_65, own)
        .verify(&text, &signature)
        .unwrap();

    let refused = repeat_until(|pause| {
        person.click((500, button(0).1));
        frame_seen.recv_timeout(pause).ok()
    });
    assert_eq!(refused, ("frame".into(), "NotAllowedError".into()));

    // The person is told why there is none, and the page waits for that.
    for (place, name) in [(4, "unknown"), (5, "carried")] {
        press(place);
        assert!(
            seen.recv_timeout(Duration::from_secs(2)).is_err(),
            "the page heard about {name} before the person"
        );
        // The Enter key
        repeat_until(|pause| {
            for event in [2, 3] {
                person.does(event, 36, (0, 0));
            }
            let (path, said) = seen.recv_timeout(pause).ok()?;
            assert_eq!((&*path, said), (name, "NotAllowedError".into()));
            Some(())
        });
    }

    // The page notices nothing of what the person does until it has its answer, and its own question
    // has to wait as well. So it can't tell whether the vault asks now.
    let was_raised = || !computer.files_with("raised").is_empty();
    assert!(!was_raised());
    for has_passkey in [true, false] {
        if has_passkey {
            computer.person_is_away();
        }
        press(8);
        thread::sleep(Duration::from_secs(1));
        for (event, detail, place) in [
            // The mouse, over the page and where the browser says that there's no passkey.
            (6, 0, (600, 500)),
            (6, 0, (400, 300)),
            (6, 0, (600, 480)),
            (4, 1, (600, 480)),
            (5, 1, (600, 480)),
            // The wheel
            (4, 5, (600, 480)),
            (5, 5, (600, 480)),
            // The key A
            (2, 38, (0, 0)),
            (3, 38, (0, 0)),
            // Out of the page, and back.
            (6, 0, (600, 20)),
            (6, 0, (600, 480)),
        ] {
            person.does(event, detail, place);
        }
        thread::sleep(Duration::from_secs(5));
        let enter = || [2, 3].map(|event| person.does(event, 36, (0, 0)));
        if has_passkey {
            enter();
            assert!(seen.recv_timeout(Duration::from_secs(1)).is_err());
            assert!(was_raised(), "a click didn't bring the question back");
            computer.person_knows(PASSWORD);
        }
        let noticed = repeat_until(|pause| {
            enter();
            seen.recv_timeout(pause).ok()
        });
        assert_eq!(noticed, ("noticed".into(), "".into()), "{has_passkey}");
    }

    // Nor does the page after it, so leaving doesn't help.
    for has_passkey in [true, false] {
        if has_passkey {
            computer.person_is_away();
        }
        person.click((500, button(2).1));
        thread::sleep(Duration::from_secs(2));
        for place in [(600, 500), (400, 300), (600, 20), (600, 480)] {
            person.does(6, 0, place);
        }
        for (event, detail) in [(4, 1), (5, 1), (4, 5), (5, 5), (2, 38), (3, 38)] {
            person.does(event, detail, (600, 480));
        }
        assert_eq!(wait_for("noticed_next"), "", "{has_passkey}");
        if has_passkey {
            computer.person_knows(PASSWORD);
        } else {
            person.does(2, 36, (0, 0));
            person.does(3, 36, (0, 0));
        }
        // From then on, it gets everything again.
        repeat_until(|pause| {
            person.does(6, 0, (600, 400));
            person.does(6, 0, (600, 480));
            seen.recv_timeout(pause).ok().filter(|it| it.0 == "moved")
        });
        repeat_until(|pause| {
            person.click(button(7));
            seen.recv_timeout(pause).ok().filter(|it| it.0 == "empty")
        });
    }

    // Only a page that the person sees can ask.
    press(6);
    assert!(wait_for("later")["id"].is_string());
    press(6);
    // Control and T open another tab.
    for (event, key) in [(2, 37), (2, 28), (3, 28), (3, 37)] {
        person.does(event, key, (0, 0));
    }
    assert_eq!(wait_for("later"), "NotAllowedError");
    browser.close();
    let _ = fs::remove_dir_all(&computer.folder);
}
