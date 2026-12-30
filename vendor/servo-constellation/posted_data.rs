/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Checks that data on its way to another page is complete.
//!
//! JavaScript values are sent as a row of 64-bit words, see `StructuredClone.cpp` in SpiderMonkey.
//! Objects that Servo adds to JavaScript, such as files, are in lists next to it, and the words
//! only have their ids. The page that gets the data relies on finding each of them there.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash};
use std::mem::take;
use std::panic::{AssertUnwindSafe, catch_unwind};

use malloc_size_of::MallocSizeOf;
use profile_traits::mem::perform_memory_report;
use servo_base::id::{Index, MessagePortId, NamespaceIndex, PipelineNamespaceId};
use servo_constellation_traits::{
    PortMessageTask, SerializableImageBitmap, StructuredSerializedData,
};

type Refused = &'static str;

const UNKNOWN: Refused = "the data has a part that isn't known";
const CUT_OFF: Refused = "the data is cut off";
const NOT_THERE: Refused = "the data is about an object that isn't there";
const WRONG_SIZE: Refused = "the data has a picture of another size than it says";

/// What each shared memory counts for besides its length. It keeps a file open, and there can only
/// be a limited number of those.
const WEIGHT_OF_SHARED_MEMORY: usize = 64 * 1024;

// SpiderMonkey's names, without `SCTAG_`.
const FLOAT_MAX: u32 = 0xFFF0_0000;
const HEADER: u32 = 0xFFF1_0000;
const NULL: u32 = 0xFFFF_0000;
const UNDEFINED: u32 = 0xFFFF_0001;
const BOOLEAN: u32 = 0xFFFF_0002;
const INT32: u32 = 0xFFFF_0003;
const STRING: u32 = 0xFFFF_0004;
const DATE_OBJECT: u32 = 0xFFFF_0005;
const REGEXP_OBJECT: u32 = 0xFFFF_0006;
const ARRAY_OBJECT: u32 = 0xFFFF_0007;
const OBJECT_OBJECT: u32 = 0xFFFF_0008;
const BOOLEAN_OBJECT: u32 = 0xFFFF_000A;
const STRING_OBJECT: u32 = 0xFFFF_000B;
const NUMBER_OBJECT: u32 = 0xFFFF_000C;
const BACK_REFERENCE_OBJECT: u32 = 0xFFFF_000D;
const MAP_OBJECT: u32 = 0xFFFF_0011;
const SET_OBJECT: u32 = 0xFFFF_0012;
const END_OF_KEYS: u32 = 0xFFFF_0013;
const SAVED_FRAME_OBJECT: u32 = 0xFFFF_0016;
const JSPRINCIPALS: u32 = 0xFFFF_0017;
const BIGINT: u32 = 0xFFFF_001D;
const BIGINT_OBJECT: u32 = 0xFFFF_001E;
const ARRAY_BUFFER_OBJECT: u32 = 0xFFFF_001F;
const TYPED_ARRAY_OBJECT: u32 = 0xFFFF_0020;
const DATA_VIEW_OBJECT: u32 = 0xFFFF_0021;
const ERROR_OBJECT: u32 = 0xFFFF_0022;
const RESIZABLE_ARRAY_BUFFER_OBJECT: u32 = 0xFFFF_0023;
const IMMUTABLE_ARRAY_BUFFER_OBJECT: u32 = 0xFFFF_0025;
const TRANSFER_MAP_HEADER: u32 = 0xFFFF_0200;
const TRANSFER_MAP_STORED_ARRAY_BUFFER: u32 = 0xFFFF_0203;

// Servo's names, from `StructuredCloneTags`.
const DOM_BLOB: u32 = 0xFFFF_8001;
const DOM_FILE: u32 = 0xFFFF_8002;
const DOM_FILE_LIST: u32 = 0xFFFF_8003;
const MESSAGE_PORT: u32 = 0xFFFF_8004;
const PRINCIPALS: u32 = 0xFFFF_8005;
const DOM_POINT_READ_ONLY: u32 = 0xFFFF_8006;
const DOM_POINT: u32 = 0xFFFF_8007;
const READABLE_STREAM: u32 = 0xFFFF_8008;
const DOM_EXCEPTION: u32 = 0xFFFF_8009;
const WRITABLE_STREAM: u32 = 0xFFFF_800A;
const TRANSFORM_STREAM: u32 = 0xFFFF_800B;
const IMAGE_BITMAP: u32 = 0xFFFF_800C;
const OFFSCREEN_CANVAS: u32 = 0xFFFF_800D;
const QUOTA_EXCEEDED_ERROR: u32 = 0xFFFF_800E;
const DOM_RECT: u32 = 0xFFFF_800F;
const DOM_RECT_READ_ONLY: u32 = 0xFFFF_8010;
const DOM_QUAD: u32 = 0xFFFF_8011;
const DOM_MATRIX: u32 = 0xFFFF_8012;
const DOM_MATRIX_READ_ONLY: u32 = 0xFFFF_8013;
const IMAGE_DATA: u32 = 0xFFFF_8014;
const CRYPTO_KEY: u32 = 0xFFFF_8015;

/// The namespace and the number of an id.
type RawId = (u32, u32);

pub(crate) fn check(data: &StructuredSerializedData) -> Result<(), Refused> {
    if !pictures(data).all(has_all_pixels) {
        return Err(WRONG_SIZE);
    }
    let mut words = Words(&data.serialized);
    if words.pair()?.0 != HEADER {
        return Err(UNKNOWN);
    }

    // Each object can only be taken out of its list once.
    let mut taken = HashSet::new();
    let ports_taken = check_transferred(&mut words, data, &mut taken)?;
    // The page expects that no ports are left at the end.
    if ports_taken != data.ports.as_ref().map(HashMap::len) {
        return Err("the data doesn't use each of its ports");
    }

    while !words.0.is_empty() {
        let (tag, value) = words.pair()?;
        match tag {
            0..=FLOAT_MAX
            | NULL
            | UNDEFINED
            | BOOLEAN
            | INT32
            | REGEXP_OBJECT
            | ARRAY_OBJECT
            | OBJECT_OBJECT
            | BOOLEAN_OBJECT
            | BACK_REFERENCE_OBJECT
            | MAP_OBJECT
            | SET_OBJECT
            | END_OF_KEYS
            | ERROR_OBJECT => {}
            STRING | STRING_OBJECT => {
                let length = u64::from(value & 0x3FFF_FFFF);
                let is_latin1 = value >> 31 == 1;
                words.skip_bytes(if is_latin1 { length } else { 2 * length })?;
            }
            DATE_OBJECT | NUMBER_OBJECT => {
                words.next()?;
            }
            BIGINT | BIGINT_OBJECT => words.skip_bytes(8 * u64::from(value & 0x7FFF_FFFF))?,
            SAVED_FRAME_OBJECT if value == JSPRINCIPALS => {
                let (tag, length) = words.pair()?;
                if tag != PRINCIPALS {
                    return Err(UNKNOWN);
                }
                words.skip_bytes(length.into())?;
            }
            SAVED_FRAME_OBJECT => {}
            ARRAY_BUFFER_OBJECT | RESIZABLE_ARRAY_BUFFER_OBJECT | IMMUTABLE_ARRAY_BUFFER_OBJECT => {
                words.skip_buffer(tag)?
            }
            // The length, the buffer, and where in the buffer it starts.
            TYPED_ARRAY_OBJECT | DATA_VIEW_OBJECT => {
                words.next()?;
                let (tag, _) = words.pair()?;
                if tag != BACK_REFERENCE_OBJECT {
                    words.skip_buffer(tag)?;
                }
                words.next()?;
            }
            _ => {
                let id = words.pair()?;
                let is_there = match tag {
                    DOM_BLOB => has(&data.blobs, id),
                    DOM_FILE => has(&data.files, id),
                    DOM_FILE_LIST => has(&data.file_lists, id),
                    DOM_POINT | DOM_POINT_READ_ONLY => has(&data.points, id),
                    DOM_RECT | DOM_RECT_READ_ONLY => has(&data.rects, id),
                    DOM_QUAD => has(&data.quads, id),
                    DOM_MATRIX | DOM_MATRIX_READ_ONLY => has(&data.matrices, id),
                    DOM_EXCEPTION => has(&data.exceptions, id),
                    QUOTA_EXCEEDED_ERROR => has(&data.quota_exceeded_errors, id),
                    IMAGE_BITMAP => has(&data.image_bitmaps, id),
                    IMAGE_DATA => has(&data.image_data, id),
                    CRYPTO_KEY => has(&data.crypto_keys, id),
                    _ => return Err(UNKNOWN),
                };
                if !is_there || !taken.insert(id) {
                    return Err(NOT_THERE);
                }
            }
        }
    }
    Ok(())
}

/// How many bytes a message takes, with the messages in the ports inside it, but without shared
/// memory.
pub(crate) fn heap_size(data: &mut StructuredSerializedData) -> usize {
    // It was received in a buffer that can be twice as large.
    data.serialized.shrink_to_fit();
    // Some systems give out more memory than asked for, so this isn't measured.
    let serialized = take(&mut data.serialized);
    let mut size = size_of::<PortMessageTask>() + serialized.len();
    perform_memory_report(|ops| size += data.size_of(ops));
    data.serialized = serialized;
    size
}

/// How much shared memory is in the data itself. Only images use it.
pub(crate) fn shared_size(data: &StructuredSerializedData) -> usize {
    pictures(data)
        .map(|image| WEIGHT_OF_SHARED_MEMORY + image.bitmap_data.shared_memory().len())
        .sum()
}

fn pictures(data: &StructuredSerializedData) -> impl Iterator<Item = &SerializableImageBitmap> {
    [&data.image_bitmaps, &data.transferred_image_bitmaps]
        .into_iter()
        .flatten()
        .flat_map(HashMap::values)
}

fn has_all_pixels(image: &SerializableImageBitmap) -> bool {
    let size = image.bitmap_data.size();
    let length = u128::from(size.width) * u128::from(size.height) * 4;
    // This panics if the picture isn't within its shared memory.
    catch_unwind(AssertUnwindSafe(|| image.bitmap_data.data().len()))
        .is_ok_and(|found| found as u128 == length)
}

/// The ports in the data, but not the ones inside those.
pub(crate) fn ports(data: &StructuredSerializedData) -> Vec<MessagePortId> {
    let streams = data.transform_streams.iter().flat_map(HashMap::values);
    data.ports
        .iter()
        .flat_map(HashMap::keys)
        .copied()
        .chain(streams.flat_map(|stream| [stream.readable.0, stream.writable.0]))
        .collect()
}

/// Checks the objects that move to the other page. Returns how many of them are ports, if any.
fn check_transferred(
    words: &mut Words,
    data: &StructuredSerializedData,
    taken: &mut HashSet<RawId>,
) -> Result<Option<usize>, Refused> {
    let mut ports = 0;
    if words
        .clone()
        .pair()
        .is_ok_and(|(tag, _)| tag == TRANSFER_MAP_HEADER)
    {
        words.next()?;
        for _ in 0..words.next()? {
            let (tag, _) = words.pair()?;
            // This is only an address within a process.
            words.next()?;
            let id = words.next()?;
            let id = (id as u32, (id >> 32) as u32);
            let is_there = match tag {
                // These are at the end of the data, like any other buffer.
                TRANSFER_MAP_STORED_ARRAY_BUFFER => continue,
                MESSAGE_PORT | READABLE_STREAM | WRITABLE_STREAM => {
                    ports += 1;
                    has(&data.ports, id)
                }
                TRANSFORM_STREAM => has(&data.transform_streams, id),
                IMAGE_BITMAP => has(&data.transferred_image_bitmaps, id),
                OFFSCREEN_CANVAS => has(&data.offscreen_canvases, id),
                _ => return Err(UNKNOWN),
            };
            if !is_there || !taken.insert(id) {
                return Err(NOT_THERE);
            }
        }
    }
    Ok((ports > 0).then_some(ports))
}

fn has<T, V, S: BuildHasher>(
    list: &Option<HashMap<NamespaceIndex<T>, V, S>>,
    (namespace, number): RawId,
) -> bool
where
    NamespaceIndex<T>: Eq + Hash,
{
    let (Some(list), Ok(index)) = (list, Index::new(number)) else {
        return false;
    };
    list.contains_key(&NamespaceIndex {
        namespace_id: PipelineNamespaceId(namespace),
        index,
    })
}

#[derive(Clone)]
struct Words<'a>(&'a [u8]);

impl Words<'_> {
    fn next(&mut self) -> Result<u64, Refused> {
        let (word, rest) = self.0.split_first_chunk().ok_or(CUT_OFF)?;
        self.0 = rest;
        Ok(u64::from_le_bytes(*word))
    }

    /// Most words are a tag, which says what comes next, and a small value.
    fn pair(&mut self) -> Result<(u32, u32), Refused> {
        let word = self.next()?;
        Ok(((word >> 32) as u32, word as u32))
    }

    /// Skips text or numbers, and what fills up their last word.
    fn skip_bytes(&mut self, length: u64) -> Result<(), Refused> {
        self.0 = length
            .checked_next_multiple_of(8)
            .and_then(|length| self.0.get(usize::try_from(length).ok()?..))
            .ok_or(CUT_OFF)?;
        Ok(())
    }

    fn skip_buffer(&mut self, tag: u32) -> Result<(), Refused> {
        let length = self.next()?;
        match tag {
            ARRAY_BUFFER_OBJECT | IMMUTABLE_ARRAY_BUFFER_OBJECT => {}
            // How large it can get.
            RESIZABLE_ARRAY_BUFFER_OBJECT => {
                self.next()?;
            }
            _ => return Err(UNKNOWN),
        }
        self.skip_bytes(length)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::ops::Range;
    use std::sync::Arc;

    use euclid::default::Size2D;
    use pixels::{Snapshot, SnapshotAlphaMode, SnapshotPixelFormat};
    use servo_base::id::{DomPointId, DomRectId, ImageBitmapId, MessagePortId};
    use servo_constellation_traits::{DomPoint, DomRect, MessagePortImpl};

    use super::*;

    const DATA: u32 = 0;

    fn words(words: &[(u32, u32)]) -> Vec<u8> {
        words
            .iter()
            .flat_map(|(tag, value)| (u64::from(*tag) << 32 | u64::from(*value)).to_le_bytes())
            .collect()
    }

    /// `undefined`, sent together with these ports.
    pub(crate) fn transferring(ports: &[MessagePortId]) -> Vec<u8> {
        let mut data = vec![(HEADER, 2)];
        if !ports.is_empty() {
            data.extend([(TRANSFER_MAP_HEADER, 0), (0, ports.len() as u32)]);
        }
        for port in ports {
            let id = (port.index.0.get(), port.namespace_id.0);
            data.extend([(MESSAGE_PORT, 4), (0, 0), id]);
        }
        data.push((UNDEFINED, 0));
        words(&data)
    }

    /// Text that takes this many bytes.
    pub(crate) fn text(length: u32) -> Vec<u8> {
        let mut data = words(&[(HEADER, 2), (STRING, 1 << 31 | length)]);
        data.resize(data.len() + length.next_multiple_of(8) as usize, 0);
        data
    }

    fn id<T>(number: u32) -> NamespaceIndex<T> {
        NamespaceIndex {
            namespace_id: PipelineNamespaceId(7),
            index: Index::new(number).unwrap(),
        }
    }

    /// Checks these words, next to a list with one point (1) and one with one rectangle (2).
    fn send(value: &[(u32, u32)]) -> Result<(), Refused> {
        let point = DomPoint {
            x: 0.,
            y: 0.,
            z: 0.,
            w: 0.,
        };
        let point_id: DomPointId = id(1);
        let rect = DomRect {
            x: 0.,
            y: 0.,
            width: 0.,
            height: 0.,
        };
        let rect_id: DomRectId = id(2);
        check(&StructuredSerializedData {
            serialized: words(&[&[(HEADER, 2)], value].concat()),
            points: Some([(point_id, point)].into_iter().collect()),
            rects: Some([(rect_id, rect)].into_iter().collect()),
            ..Default::default()
        })
    }

    #[test]
    fn honest_data_passes() {
        let latin1 = 1 << 31;
        send(&[
            (ARRAY_OBJECT, 9),
            (INT32, 0),
            (0x4000_0000, 0),
            (INT32, 1),
            (STRING, latin1 | 9),
            (DATA, 0),
            (DATA, 0),
            (INT32, 2),
            (STRING, 5),
            (DATA, 0),
            (DATA, 0),
            (INT32, 3),
            (DOM_POINT, 0),
            (7, 1),
            (INT32, 4),
            (BIGINT, 2),
            (DATA, 0),
            (DATA, 0),
            (INT32, 5),
            (TYPED_ARRAY_OBJECT, 1),
            (0, 3),
            (ARRAY_BUFFER_OBJECT, 0),
            (0, 3),
            (DATA, 0),
            (0, 0),
            (INT32, 6),
            (DOM_RECT, 0),
            (7, 2),
            (END_OF_KEYS, 0),
        ])
        .unwrap();
    }

    #[test]
    fn numbers_and_text_can_look_like_objects() {
        let point = [(DOM_POINT, 0), (7, 9)];
        let two_words = [(STRING, 8), (DATE_OBJECT, 0), (0, 0), (NUMBER_OBJECT, 0)];
        send(&[&two_words[..1], &point].concat()).unwrap();
        send(&[&[(ARRAY_BUFFER_OBJECT, 0), (0, 15)], &point[..]].concat()).unwrap();
        send(&[&[(BIGINT, 2)], &point[..]].concat()).unwrap();
        send(&[(DATE_OBJECT, 0), point[0]]).unwrap();
        // The place where the array starts in the buffer.
        send(&[
            (TYPED_ARRAY_OBJECT, 1),
            (0, 0),
            (BACK_REFERENCE_OBJECT, 0),
            point[0],
        ])
        .unwrap();
        // The same words right after such a value count.
        for before in [
            &[(STRING, 0)][..],
            &[(DATE_OBJECT, 0), (STRING, 8)],
            &[
                (TYPED_ARRAY_OBJECT, 1),
                (0, 0),
                (BACK_REFERENCE_OBJECT, 0),
                (STRING, 8),
            ],
        ] {
            assert_eq!(send(&[before, &point].concat()), Err(NOT_THERE));
        }
    }

    #[test]
    fn objects_have_to_be_there() {
        send(&[(DOM_POINT, 0), (7, 1)]).unwrap();
        for value in [
            // Not in the list, in the list of another type, a number that can't be.
            &[(DOM_POINT, 0), (7, 3)][..],
            &[(DOM_POINT, 0), (7, 2)],
            &[(DOM_POINT, 0), (7, 0)],
            &[(DOM_FILE, 0), (7, 2)],
            &[(DOM_POINT, 0), (7, 1), (DOM_POINT_READ_ONLY, 0), (7, 1)],
        ] {
            assert_eq!(send(value), Err(NOT_THERE));
        }
        // Tags that nobody has, and ones that only belong at the start.
        for tag in [
            0xFFFF_0300,
            0xFFFF_8000,
            0xFFFF_8016,
            u32::MAX,
            HEADER,
            MESSAGE_PORT,
        ] {
            assert_eq!(send(&[(tag, 0), (7, 1)]), Err(UNKNOWN));
        }
        for value in [&[(DOM_POINT, 0)][..], &[(STRING, 8)], &[(BIGINT, u32::MAX)]] {
            assert_eq!(send(value), Err(CUT_OFF));
        }
        assert!(check(&StructuredSerializedData::default()).is_err());
    }

    #[test]
    fn pictures_have_all_their_pixels() {
        let send = |width, height, range: Range<usize>| {
            let picture = Snapshot::from_arc_vec(
                Size2D::new(width, height),
                SnapshotPixelFormat::RGBA,
                SnapshotAlphaMode::Opaque,
                Arc::new(vec![0; 32]),
                range,
            );
            let picture = SerializableImageBitmap {
                bitmap_data: picture.into_shared(),
            };
            let picture_id: ImageBitmapId = id(1);
            let pictures = Some([(picture_id, picture)].into_iter().collect());
            let copied = check(&StructuredSerializedData {
                serialized: words(&[(HEADER, 2), (IMAGE_BITMAP, 0), (7, 1)]),
                image_bitmaps: pictures.clone(),
                ..Default::default()
            });
            let moved = check(&StructuredSerializedData {
                serialized: words(&[
                    (HEADER, 2),
                    (TRANSFER_MAP_HEADER, 0),
                    (0, 1),
                    (IMAGE_BITMAP, 4),
                    (0, 0),
                    (1, 7),
                    (UNDEFINED, 0),
                ]),
                transferred_image_bitmaps: pictures,
                ..Default::default()
            });
            assert_eq!(copied, moved);
            copied
        };
        send(4, 2, 0..32).unwrap();
        send(2, 2, 16..32).unwrap();
        send(0, 5, 0..0).unwrap();
        for (width, height, range) in [
            (4, 2, 0..16),
            (1, 1, 0..32),
            (4, 2, 16..48),
            (0, 0, 40..40),
            (u32::MAX, u32::MAX, 0..32),
            (u32::MAX, u32::MAX, 16..48),
        ] {
            assert_eq!(send(width, height, range), Err(WRONG_SIZE));
        }
    }

    #[test]
    fn each_port_has_to_be_used() {
        let send = |used: &[MessagePortId], there: &[MessagePortId]| {
            let ports = there
                .iter()
                .map(|port| (*port, MessagePortImpl::new(*port)));
            check(&StructuredSerializedData {
                serialized: transferring(used),
                ports: Some(ports.collect()),
                ..Default::default()
            })
        };
        send(&[id(1), id(2)], &[id(2), id(1)]).unwrap();
        assert!(send(&[id(1)], &[id(1), id(2)]).is_err());
        assert!(send(&[id(1), id(2)], &[id(1)]).is_err());
        assert!(send(&[id(1), id(1)], &[id(1), id(2)]).is_err());
        assert!(send(&[], &[id(1)]).is_err());
        assert!(send(&[], &[]).is_err());
    }
}
