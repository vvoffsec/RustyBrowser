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
/// colors of a late picture, and the length and loudness of a sound.
const PAGE: &str = r#"<!DOCTYPE html>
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
const readOther = async () => {
    const video = document.createElement("video");
    video.muted = true;
    video.src = `http://localhost:${location.port}/vp9.webm`;
    await event(video, "loadeddata");
    context.drawImage(video, 0, 0);
    video.src = "sound.mp3";
    await event(video, "loadeddata");
    const canvas = Object.assign(document.createElement("canvas"), { width: 320, height: 180 }).getContext("2d");
    canvas.drawImage(video, 0, 0);
    return canvas.getImageData(0, 0, 320, 180).data.some(value => value) ? "a picture" : "nothing";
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
    results.set("other site", await readOther().catch(String));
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
            if let Some(report) = answer(connection.unwrap()) {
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
    assert_eq!(results.len(), 10);
    for (name, result) in results {
        let expected = match &*name {
            "other site" => "nothing",
            name if name.starts_with("loud") => "played, paused",
            name if name.starts_with("sound") => "0.5 s, loud",
            _ => "r,g,b,rgb",
        };
        assert_eq!(result, expected, "{name}");
    }
}

/// Gives out the page or a video, or returns the report.
fn answer(mut connection: TcpStream) -> Option<Url> {
    let mut lines = BufReader::new(connection.try_clone().ok()?)
        .lines()
        .map_while(Result::ok);
    let request = lines.next()?;
    // Closing with unread data would cut the answer off.
    lines.take_while(|line| !line.is_empty()).for_each(drop);
    let path = request.split(' ').nth(1)?;
    let report = path
        .starts_with("/report?")
        .then(|| Url::parse("http://127.0.0.1").unwrap().join(path));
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
