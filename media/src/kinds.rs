//! Which kinds of files and codecs can be played, for pages that ask.

use servo_media::SupportsMediaType;

/// The two parts of a type such as `video/webm; codecs="vp9, opus"`.
pub fn parts(kind: &str) -> (String, Option<&str>) {
    let (container, parameters) = kind.split_once(';').unwrap_or((kind, ""));
    let codecs = parameters.split(';').find_map(|parameter| {
        // The value itself can't have a semicolon.
        let (name, value) = parameter.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("codecs")
            .then(|| value.trim().trim_matches('"'))
    });
    (container.trim().to_ascii_lowercase(), codecs)
}

/// Answers for such a type.
pub fn support(kind: &str) -> SupportsMediaType {
    let (container, codecs) = parts(kind);
    let can_play: fn(&str) -> bool = match container.as_str() {
        "video/webm" => |codec| is_webm_video(codec) || is_webm_sound(codec),
        "audio/webm" => is_webm_sound,
        "video/mp4" | "video/x-m4v" => |codec| is_mp4_video(codec) || is_mp4_sound(codec),
        "audio/mp4" | "audio/x-m4a" => is_mp4_sound,
        "audio/ogg" | "application/ogg" => |codec| is_webm_sound(codec) || codec == "flac",
        "audio/aac" | "audio/aacp" => |codec| codec == "mp4a.40.2",
        "audio/mpeg" | "audio/mp3" => |codec| codec == "mp3",
        "audio/flac" | "audio/x-flac" => |codec| codec == "flac",
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => |codec| codec == "1",
        _ => return SupportsMediaType::No,
    };
    match codecs {
        None | Some("") => SupportsMediaType::Maybe,
        Some(codecs) if codecs.split(',').all(|codec| can_play(codec.trim())) => {
            SupportsMediaType::Probably
        }
        Some(_) => SupportsMediaType::No,
    }
}

fn is_webm_video(codec: &str) -> bool {
    let codec = codec.to_ascii_lowercase();
    matches!(codec.as_str(), "vp8" | "vp8.0" | "vp9" | "vp9.0") || is_free(&codec)
}

fn is_webm_sound(codec: &str) -> bool {
    matches!(codec, "opus" | "vorbis")
}

/// Those with parameters, such as `vp09.00.10.08` and `av01.0.04M.08`.
fn is_free(codec: &str) -> bool {
    ["vp09.", "av01."]
        .iter()
        .any(|start| codec.starts_with(start))
}

fn is_mp4_video(codec: &str) -> bool {
    is_free(codec) || is_h264(codec)
}

/// The next two digits are the profile. Not all systems can decode others than baseline, main and
/// high.
fn is_h264(codec: &str) -> bool {
    #[cfg(target_os = "linux")]
    if !crate::openh264::is_on() {
        return false;
    }
    let profile = codec
        .strip_prefix("avc1.")
        .or_else(|| codec.strip_prefix("avc3."));
    let profile = profile.and_then(|rest| rest.get(..2)).unwrap_or_default();
    ["42", "4d", "64"]
        .iter()
        .any(|known| profile.eq_ignore_ascii_case(known))
}

fn is_mp4_sound(codec: &str) -> bool {
    match codec {
        "mp4a.40.2" | "mp4a.67" | "opus" | "Opus" | "flac" | "fLaC" => true,
        "mp3" | "mp4a.69" | "mp4a.6B" | "mp4a.6b" => true,
        // HE-AAC, which only the decoders of Windows and macOS know.
        "mp4a.40.5" | "mp4a.40.29" => cfg!(not(target_os = "linux")),
        _ => false,
    }
}
