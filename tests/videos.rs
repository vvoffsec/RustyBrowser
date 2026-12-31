//! Plays videos in the real browser, and looks at their pictures. On Linux, this loads the decoder
//! for H.264 from Cisco:
//!
//!     cargo test --test videos -- --ignored

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use std::{fs, thread};

use url::Url;

/// Longer than this takes on a slow computer.
const LONG: Duration = Duration::from_secs(300);

/// The quarters of each video have a color each, and the last one gets brighter. The page reports the
/// colors of a late picture, and the length and loudness of a sound. Its rules name one address of
/// the other site, but don't count for the path that a redirect leads to.
const PAGE: &str = r#"<!DOCTYPE html>
<meta http-equiv="Content-Security-Policy"
    content="media-src 'self' blob: http://localhost:*/vp9.webm">
<canvas width=320 height=180></canvas>
<script>
const context = document.querySelector("canvas").getContext("2d");
const color = (x, y) => {
    const [red, green, blue] = context.getImageData(x, y, 1, 1).data;
    const name = (is, name) => is ? name : "";
    return name(red > 128, "r") + name(green > 128, "g") + name(blue > 128, "b");
};
const event = (target, name) => new Promise((done, fail) => {
    target.addEventListener(name, done, { once: true });
    target.addEventListener("error", () => fail(target.error?.message ?? "error"), { once: true });
});
const play = async src => {
    const video = document.createElement("video");
    video.muted = true;
    document.body.append(video);
    const ended = event(video, "ended");
    if (src === "added.mp4") {
        const source = new MediaSource();
        video.src = URL.createObjectURL(source);
        await event(source, "sourceopen");
        const buffer = source.addSourceBuffer('video/mp4; codecs="avc1.640014, mp4a.40.2"');
        buffer.appendBuffer(await (await fetch(src)).arrayBuffer());
        await event(buffer, "updateend");
        source.endOfStream();
    } else {
        video.src = src;
    }
    video.play().catch(() => {});
    await ended;
    const shown = event(video, "seeked");
    video.currentTime = 0.75;
    await shown;
    context.clearRect(0, 0, 320, 180);
    context.drawImage(video, 0, 0);
    video.remove();
    return [color(80, 45), color(240, 45), color(80, 135), color(240, 135)].join();
};
const listen = async src => {
    const data = await (await fetch(src)).arrayBuffer();
    const sound = await new OfflineAudioContext(1, 1, 48000).decodeAudioData(data);
    const loudest = sound.getChannelData(0).reduce((a, b) => Math.max(a, Math.abs(b)), 0);
    return `${sound.duration.toFixed(1)} s, ${loudest > 0.05 ? "loud" : "silent"}`;
};
// Shows a video from another site, and then has a file without pictures in the same element. The page
// may show the other site's picture, but not read it.
const readOther = async change => {
    const video = document.createElement("video");
    video.muted = true;
    video.src = `http://localhost:${location.port}/vp9.webm`;
    await event(video, "loadeddata");
    context.drawImage(video, 0, 0);
    await change(video);
    await event(video, "loadeddata");
    const canvas = Object.assign(document.createElement("canvas"), { width: 320, height: 180 }).getContext("2d");
    canvas.drawImage(video, 0, 0);
    return canvas.getImageData(0, 0, 320, 180).data.some(value => value) ? "a picture" : "nothing";
};
// How a file ends whose parts come from different addresses.
const join = async src => {
    const video = document.createElement("video");
    video.src = src;
    const error = await event(video, "loadeddata").then(() => "plays", () => "fails");
    return `${error}, ${video.videoWidth}`;
};
// Nobody has used this page, so an element that was silent has to stop when that ends.
const getLoud = async (beSilent, beLoud) => {
    const audio = new Audio("sound.mp3");
    audio.loop = true;
    await event(audio, "loadeddata");
    beSilent(audio);
    await audio.play();
    const wasPlaying = !audio.paused;
    beLoud(audio);
    return `${wasPlaying ? "played" : "silent"}, ${audio.paused ? "paused" : "plays"}`;
};
(async () => {
    const results = new URLSearchParams();
    for (const src of ["h264.mp4", "added.mp4", "vp8.webm", "vp9.webm", "av1.webm"])
        results.set(src, await play(src).catch(String));
    for (const src of ["h264.mp4", "vp9.webm"])
        results.set("sound of " + src, await listen(src).catch(String));
    results.set("other site", await readOther(
        video => { video.src = "sound.mp3"; }).catch(String));
    results.set("other site, then an object", await readOther(async video => {
        video.srcObject = await (await fetch("sound.mp3")).blob();
    }).catch(String));
    for (const src of ["mixed/part", "mixed/whole", "switched/part", "grown/part", "moved/part", "moved/away"])
        results.set(src, await join(src).catch(String));
    results.set("loud by attribute", await getLoud(
        audio => audio.setAttribute("muted", ""), audio => audio.removeAttribute("muted")).catch(String));
    results.set("loud by direction", await getLoud(
        audio => audio.playbackRate = -1, audio => audio.playbackRate = 1).catch(String));
    fetch("/report?" + results);
})();
</script>
"#;

#[test]
#[ignore = "opens a browser window"]
fn videos_show_their_pictures() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    let forbidden = TcpListener::bind("127.0.0.1:0").unwrap();
    let forbidden_address = forbidden.local_addr().unwrap().to_string();
    let folder = std::env::temp_dir().join(format!("rustybrowser-{}-videos", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let mut browser = Command::new(env!("CARGO_BIN_EXE_rustybrowser"))
        .arg(address)
        .envs(
            ["TMPDIR", "TMP", "TEMP", "XDG_CONFIG_HOME", "XDG_DATA_HOME"]
                .map(|name| (name, &folder)),
        )
        .spawn()
        .unwrap();
    let (sender, reports) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for connection in server.incoming() {
            if let Some(report) = answer(connection.unwrap(), &forbidden_address) {
                let _ = sender.send(report);
            }
        }
    });
    let report = reports.recv_timeout(LONG);
    let _ = browser.kill();
    let _ = browser.wait();
    let _ = fs::remove_dir_all(&folder);

    let report = report.expect("the page reports nothing");
    let results: BTreeMap<_, _> = report.query_pairs().collect();
    for (name, result) in &results {
        println!("{name}: {result}");
    }
    assert_eq!(results.len(), 17);
    forbidden.set_nonblocking(true).unwrap();
    assert!(forbidden.accept().is_err(), "the browser went there");
    for (name, result) in results {
        let expected = match &*name {
            "mixed/part" | "mixed/whole" | "switched/part" | "grown/part" | "moved/away" => {
                "fails, 0"
            }
            "moved/part" => "plays, 320",
            name if name.starts_with("other site") => "nothing",
            name if name.starts_with("loud") => "played, paused",
            name if name.starts_with("sound") => "0.5 s, loud",
            _ => "r,g,b,rgb",
        };
        assert_eq!(result, expected, "{name}");
    }
}

/// Gives out the page or a video, or returns the report.
fn answer(mut connection: TcpStream, forbidden: &str) -> Option<Url> {
    let mut lines = BufReader::new(connection.try_clone().ok()?)
        .lines()
        .map_while(Result::ok);
    let request = lines.next()?;
    // Closing with unread data would cut the answer off.
    let headers: Vec<_> = lines
        .take_while(|line| !line.is_empty())
        .map(|line| line.to_lowercase())
        .collect();
    let header = |name| headers.iter().find_map(|line| line.strip_prefix(name));
    let path = request.split(' ').nth(1)?;
    let report = path
        .starts_with("/report?")
        .then(|| Url::parse("http://127.0.0.1").unwrap().join(path));
    let kinds = ["/mixed/", "/switched/", "/grown/", "/moved/"];
    if kinds.iter().any(|kind| path.starts_with(kind)) {
        let start = header("range: bytes=")?.strip_suffix('-')?.parse().ok()?;
        answer_part(&mut connection, path, start, header("host: ")?, forbidden);
        return None;
    }
    let body = match path {
        "/" => PAGE.into(),
        _ => fs::read(Path::new("tests/videos").join(&path[1..])).unwrap_or_default(),
    };
    let kind = if path == "/" {
        "text/html"
    } else {
        "application/octet-stream"
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = connection
        .write_all(head.as_bytes())
        .and_then(|()| connection.write_all(&body));
    report?.ok()
}

/// Gives out the start of a video, and the rest after the next request:
///
/// - `mixed`: that request is led to another site.
/// - `switched`: it's led to another address of the same site.
/// - `grown`: the file has another size then.
/// - `moved`: the first request is led to another site, which has all of the file. With `away`, that
///   one leads the next request to an address that the rules of the page forbid.
fn answer_part(connection: &mut TcpStream, path: &str, start: usize, host: &str, forbidden: &str) {
    /// Ends before the size of the picture.
    const FIRST: usize = 64;
    let video = fs::read("tests/videos/vp9.webm").unwrap();
    let (kind, name) = path[1..].split_once('/').unwrap();
    let is_other_site = host.starts_with("localhost");
    let other_site = host.replace("127.0.0.1", "localhost");
    let redirect = |to: String| (format!("302 Found\r\nLocation: http://{to}"), &[][..]);
    let (status, body) = match (kind, name) {
        ("mixed", _) if start > 0 && !is_other_site => redirect(format!("{other_site}{path}")),
        ("switched", "part") if start > 0 => redirect(format!("{host}/switched/other")),
        ("moved", _) if start == 0 && !is_other_site => redirect(format!("{other_site}{path}")),
        ("moved", "away") if start > 0 => redirect(format!("{forbidden}/")),
        ("moved", _) if !is_other_site => ("404 Not Found".to_owned(), &[][..]),
        (_, "whole") if is_other_site => ("200 OK".to_owned(), &video[..]),
        _ => {
            let end = if start == 0 { FIRST } else { video.len() };
            let size = video.len() + usize::from(kind == "grown" && start > 0);
            let range = format!("bytes {start}-{}/{size}", end - 1);
            let status = format!("206 Partial Content\r\nContent-Range: {range}");
            (status, &video[start..end])
        }
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: video/webm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = connection
        .write_all(head.as_bytes())
        .and_then(|()| connection.write_all(body));
}
