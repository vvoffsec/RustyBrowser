//! Reads small pictures of every kind that pages can show, whole and in parts.

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use pixels::{CorsStatus, load_from_memory, read_size};

/// All of these are 9 by 7 pixels large.
const PICTURES: [(&str, &str); 8] = [
    (
        "png",
        "\
        iVBORw0KGgoAAAANSUhEUgAAAAkAAAAHCAIAAABV+fA3AAAAHUlEQVR42mM8IafBgAMwMeAGxMlZPLqOJsdIA/sA\
        7akEGsrYQdEAAAAASUVORK5CYII=",
    ),
    (
        "gif",
        "R0lGODdhCQAHAIEAAMgeKAAA/wAAAAAAACwAAAAACQAHAAAIEQABCBxIsKDBgwIDIFzIsGBAADs=",
    ),
    (
        "jpeg",
        "\
        /9j/4AAQSkZJRgABAQAAAQABAAD/2wBDACgcHiMeGSgjISMtKygwPGRBPDc3PHtYXUlkkYCZlo+AjIqgtObDoKra\
        rYqMyP/L2u71////m8H////6/+b9//j/2wBDASstLTw1PHZBQXb4pYyl+Pj4+Pj4+Pj4+Pj4+Pj4+Pj4+Pj4+Pj4\
        +Pj4+Pj4+Pj4+Pj4+Pj4+Pj4+Pj4+Pj4+Pj/wAARCAAHAAkDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAA\
        AAT/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFQEBAQAAAAAAAAAAAAAAAAAAAwX/xAAUEQEAAAAAAAAAAAAAAAAA\
        AAAA/9oADAMBAAIRAxEAPwCYAag//9k=",
    ),
    (
        "bmp",
        "\
        Qk1aAAAAAAAAAD4AAAAoAAAACQAAAAcAAAABAAEAAAAAABwAAADEDgAAxA4AAAIAAAACAAAAAAAAAP////8kAAAA\
        SQAAACSAAACJAAAAJAAAAEkAAAAiAAAA",
    ),
    (
        "ico",
        "\
        AAABAAEACQcAAAAAIAAkAQAAFgAAACgAAAAJAAAADgAAAAEAIAAAAAAA/AAAAMQOAADEDgAAAAAAAAAAAAAoHsj/\
        KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/yge\
        yP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP//AAD/KB7I/ygeyP8oHsj/\
        KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/AwIBBCgeyP8oHsj/KB7I/yge\
        yP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8oHsj/KB7I/ygeyP8=",
    ),
    (
        "webp lossless",
        "UklGRiwAAABXRUJQVlA4TB8AAAAvCIABAA8wHoP8lP/5Dx6oaduAUfkD7rlBRPQ/hBE6AA==",
    ),
    (
        "webp lossy",
        "UklGRjIAAABXRUJQVlA4ICYAAABwAQCdASoJAAcAB0CWJbACdAFAAAD+4uBJj0Vr+1P3s/CgsAAAAA==",
    ),
    (
        "webp extended",
        "\
        UklGRlwAAABXRUJQVlA4WAoAAAAQAAAACAAABgAAQUxQSA4AAAABD/CC/4iIMAIR/Q8CAFZQOCAoAAAAcAEAnQEq\
        CQAHAAdAliWwAnQBQAAA/uLqRcmriGbwcrv0f+p/2xgwAA==",
    ),
];

#[test]
fn the_size_of_a_picture_is_known_early() {
    for (kind, file) in PICTURES {
        let file = BASE64_STANDARD.decode(file).unwrap();
        let size = |length| read_size(&file[..length]).map(|size| (size.width, size.height));
        assert_eq!(size(file.len()), Some((9, 7)), "{kind}");
        // The parts say nothing, or the right size, and not only the whole file says it.
        assert!((0..file.len()).all(|length| size(length).is_none_or(|size| size == (9, 7))));
        assert!(size(file.len() - 1).is_some(), "{kind}");
        let picture = load_from_memory(&file, CorsStatus::Safe).unwrap();
        assert_eq!((picture.metadata.width, picture.metadata.height), (9, 7));
    }
}
