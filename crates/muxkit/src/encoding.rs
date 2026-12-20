use std::borrow::Cow;
use std::io::Read;

use flate2::read::ZlibDecoder;

use crate::ebml::{children, uint_child};
use crate::{Error, id};

/// The most bytes a frame or a CodecPrivate inflates to. Past it the data
/// is taken as damaged
const MOST_INFLATED_BYTES: u64 = 1 << 28;

/// The scope bit of a ContentEncoding that covers the frames
const SCOPE_FRAMES: u64 = 1;

/// The scope bit of a ContentEncoding that covers the CodecPrivate
const SCOPE_CODEC_PRIVATE: u64 = 2;

/// One ContentEncoding of a TrackEntry, as the file states it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentEncoding {
    pub order: u64,
    /// Bit 1 covers the frames, bit 2 the CodecPrivate
    pub scope: u64,
    /// 0 for a compression, 1 for an encryption
    pub kind: u64,
    /// ContentCompAlgo. A compression without a ContentCompression is zlib,
    /// algorithm 0
    pub algorithm: u64,
    /// ContentCompSettings. Header stripping keeps the stripped bytes here
    pub settings: Vec<u8>,
}

impl ContentEncoding {
    /// Each ContentEncoding of the ContentEncodings whose data is `data`
    pub fn read_all(data: &[u8]) -> Result<Vec<ContentEncoding>, Error> {
        let mut encodings = Vec::new();
        for element in children(data)? {
            if element.header.id != id::CONTENT_ENCODING {
                continue;
            }

            let fields = children(element.data)?;
            let compression = fields
                .iter()
                .find(|field| field.header.id == id::CONTENT_COMPRESSION)
                .map(|field| children(field.data))
                .transpose()?
                .unwrap_or_default();
            let settings = compression
                .iter()
                .find(|field| field.header.id == id::CONTENT_COMP_SETTINGS);
            encodings.push(ContentEncoding {
                order: uint_child(&fields, id::CONTENT_ENCODING_ORDER)?.unwrap_or(0),
                scope: uint_child(&fields, id::CONTENT_ENCODING_SCOPE)?.unwrap_or(SCOPE_FRAMES),
                kind: uint_child(&fields, id::CONTENT_ENCODING_TYPE)?.unwrap_or(0),
                algorithm: uint_child(&compression, id::CONTENT_COMP_ALGO)?.unwrap_or(0),
                settings: settings
                    .map(|field| field.data.to_vec())
                    .unwrap_or_default(),
            });
        }

        Ok(encodings)
    }
}

/// How a track's frames and CodecPrivate are decoded
#[derive(Debug, Clone, Default)]
pub struct Decoder {
    /// In the order they are undone
    steps: Vec<Step>,
}

#[derive(Debug, Clone)]
struct Step {
    scope: u64,
    undo: Undo,
}

#[derive(Debug, Clone)]
enum Undo {
    Inflate,
    /// Puts the stripped bytes back in front
    PutBack(Vec<u8>),
}

/// What a track is when its frames are encoded as `Decoder` cannot undo:
/// `is encrypted`, `is compressed with bzlib`. `kind` is the
/// ContentEncodingType, and `algorithm` the ContentCompAlgo. `None` for zlib
/// and header stripping
pub fn unread_encoding(kind: u64, algorithm: u64) -> Option<String> {
    match (kind, algorithm) {
        (0, 0 | 3) => None,
        (0, 1) => Some("is compressed with bzlib".to_owned()),
        (0, 2) => Some("is compressed with LZO".to_owned()),
        (0, algorithm) => Some(format!("is compressed with algorithm {algorithm}")),
        (1, _) => Some("is encrypted".to_owned()),
        (kind, _) => Some(format!("has a content encoding of type {kind}")),
    }
}

impl Decoder {
    /// The decoder of `encodings`. Fails naming an encoding it cannot
    /// undo
    pub fn new(encodings: &[ContentEncoding]) -> Result<Decoder, String> {
        let mut ordered: Vec<&ContentEncoding> = encodings.iter().collect();
        // the highest order is undone first
        ordered.sort_by_key(|encoding| std::cmp::Reverse(encoding.order));

        let mut steps = Vec::new();
        for encoding in ordered {
            if let Some(reason) = unread_encoding(encoding.kind, encoding.algorithm) {
                return Err(reason);
            }

            let undo = match encoding.algorithm {
                0 => Undo::Inflate,
                _ if encoding.settings.is_empty() => continue,
                _ => Undo::PutBack(encoding.settings.clone()),
            };
            steps.push(Step {
                scope: encoding.scope,
                undo,
            });
        }

        Ok(Decoder { steps })
    }

    /// Whether a frame comes out other than it is stored
    pub(crate) fn changes_frames(&self) -> bool {
        self.steps.iter().any(|step| step.scope & SCOPE_FRAMES != 0)
    }

    /// Whether a CodecPrivate comes out other than it is stored
    pub(crate) fn changes_codec_private(&self) -> bool {
        (self.steps.iter()).any(|step| step.scope & SCOPE_CODEC_PRIVATE != 0)
    }

    /// A frame as the codec wrote it
    pub fn frame<'a>(&self, data: &'a [u8]) -> Result<Cow<'a, [u8]>, String> {
        self.decode(data, SCOPE_FRAMES)
    }

    /// The CodecPrivate, or a CodecState, as the codec wrote it
    pub fn codec_private<'a>(&self, data: &'a [u8]) -> Result<Cow<'a, [u8]>, String> {
        self.decode(data, SCOPE_CODEC_PRIVATE)
    }

    /// Appends a frame as the codec wrote it to `out`, which a caller uses
    /// again for the next frame. A frame that fails may leave a part of
    /// itself in `out`
    pub(super) fn frame_onto(&self, data: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        self.decode_onto(data, SCOPE_FRAMES, out)
    }

    /// `codec_private`, appended to `out` as `frame_onto` appends a frame
    pub(super) fn codec_private_onto(&self, data: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        self.decode_onto(data, SCOPE_CODEC_PRIVATE, out)
    }

    fn decode<'a>(&self, data: &'a [u8], scope: u64) -> Result<Cow<'a, [u8]>, String> {
        let mut decoded = Cow::Borrowed(data);
        for step in self.steps.iter().filter(|step| step.scope & scope != 0) {
            let mut undone = Vec::new();
            step.undo.onto(&decoded, &mut undone)?;
            decoded = Cow::Owned(undone);
        }

        Ok(decoded)
    }

    /// One encoding, which nearly every encoded track has, is undone
    /// straight into `out`. More go through a buffer each
    fn decode_onto(&self, data: &[u8], scope: u64, out: &mut Vec<u8>) -> Result<(), String> {
        let mut steps = self.steps.iter().filter(|step| step.scope & scope != 0);
        match (steps.next(), steps.next()) {
            (None, _) => out.extend_from_slice(data),
            (Some(only), None) => only.undo.onto(data, out)?,
            _ => out.extend_from_slice(&self.decode(data, scope)?),
        }

        Ok(())
    }
}

impl Undo {
    /// Appends `data`, with this encoding undone, to `out`
    fn onto(&self, data: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        match self {
            Undo::Inflate => inflate_onto(data, out),
            Undo::PutBack(stripped) => {
                out.reserve(stripped.len() + data.len());
                out.extend_from_slice(stripped);
                out.extend_from_slice(data);
                Ok(())
            }
        }
    }
}

/// Appends `data`, inflated from its zlib stream, to `out`. Bytes after the
/// stream's end are left out
fn inflate_onto(data: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    let start = out.len();
    out.reserve(data.len() * 2);
    ZlibDecoder::new(data)
        .take(MOST_INFLATED_BYTES + 1)
        .read_to_end(out)
        .map_err(|e| format!("has data that cannot be decompressed: {e}"))?;
    if (out.len() - start) as u64 > MOST_INFLATED_BYTES {
        return Err(format!(
            "has data that decompresses to more than {MOST_INFLATED_BYTES} bytes"
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;
    use crate::testing::Element;
    use crate::testing::zlib;

    fn compression(algorithm: u64, settings: &[u8]) -> ContentEncoding {
        ContentEncoding {
            order: 0,
            scope: SCOPE_FRAMES,
            kind: 0,
            algorithm,
            settings: settings.to_vec(),
        }
    }

    #[test]
    fn a_content_encoding_without_a_compression_is_zlib_on_the_frames() {
        let encodings = Element::Master(
            id::CONTENT_ENCODINGS,
            vec![Element::Master(id::CONTENT_ENCODING, Vec::new())],
        );
        let read = ContentEncoding::read_all(&encodings.data()).unwrap();
        assert_eq!(read, [compression(0, &[])]);

        let decoder = Decoder::new(&read).unwrap();
        assert_eq!(decoder.frame(&zlib(b"frame")).unwrap(), &b"frame"[..]);
        assert_eq!(
            decoder.codec_private(b"stored").unwrap(),
            &b"stored"[..],
            "the scope leaves the CodecPrivate out"
        );
    }

    #[test]
    fn a_scope_of_3_compresses_the_codec_private_too() {
        let compressed = Element::Master(
            id::CONTENT_COMPRESSION,
            vec![Element::uint(id::CONTENT_COMP_ALGO, 0)],
        );
        let encoding = Element::Master(
            id::CONTENT_ENCODING,
            vec![Element::uint(id::CONTENT_ENCODING_SCOPE, 3), compressed],
        );
        let encodings = Element::Master(id::CONTENT_ENCODINGS, vec![encoding]);
        let read = ContentEncoding::read_all(&encodings.data()).unwrap();
        let decoder = Decoder::new(&read).unwrap();
        assert_eq!(decoder.codec_private(&zlib(b"cp")).unwrap(), &b"cp"[..]);
        assert_eq!(decoder.frame(&zlib(b"frame")).unwrap(), &b"frame"[..]);
    }

    #[test]
    fn header_stripping_puts_the_bytes_back_and_empty_settings_change_nothing() {
        let stripped = Decoder::new(&[compression(3, &[0x0B, 0x77])]).unwrap();
        assert_eq!(stripped.frame(&[1, 2]).unwrap(), &[0x0B, 0x77, 1, 2][..]);

        let empty = Decoder::new(&[compression(3, &[])]).unwrap();
        assert!(matches!(empty.frame(&[1, 2]).unwrap(), Cow::Borrowed(_)));
    }

    #[test]
    fn the_highest_order_is_undone_first() {
        let mut outer = compression(3, &[0x78]);
        outer.order = 1;
        let inner = compression(0, &[]);
        // the frame was compressed first, then had its first byte stripped
        let compressed = zlib(b"frame");
        let decoder = Decoder::new(&[inner, outer]).unwrap();
        assert_eq!(decoder.frame(&compressed[1..]).unwrap(), &b"frame"[..]);
    }

    #[test]
    fn a_frame_is_appended_as_it_is_given() {
        let mut outer = compression(3, &[0x78]);
        outer.order = 1;
        let compressed = zlib(b"frame");
        let decoders = [
            (Decoder::default(), &b"frame"[..]),
            (
                Decoder::new(&[compression(0, &[])]).unwrap(),
                &compressed[..],
            ),
            (Decoder::new(&[compression(3, b"fr")]).unwrap(), &b"ame"[..]),
            (
                Decoder::new(&[compression(0, &[]), outer]).unwrap(),
                &compressed[1..],
            ),
        ];
        for (decoder, stored) in decoders {
            let mut out = b"held".to_vec();
            decoder.frame_onto(stored, &mut out).unwrap();
            assert_eq!(out, b"heldframe");
            assert_eq!(decoder.frame(stored).unwrap(), &b"frame"[..]);

            let mut out = b"held".to_vec();
            decoder.codec_private_onto(b"stored", &mut out).unwrap();
            assert_eq!(out, b"heldstored", "the scope leaves the CodecPrivate out");
        }

        let inflates = Decoder::new(&[compression(0, &[])]).unwrap();
        assert!(inflates.frame_onto(b"no zlib", &mut Vec::new()).is_err());
    }

    #[test]
    fn encryption_bzlib_lzo_and_gzip_are_refused() {
        let encrypted = ContentEncoding {
            kind: 1,
            ..compression(0, &[])
        };
        assert_eq!(Decoder::new(&[encrypted]).unwrap_err(), "is encrypted");
        assert!(
            Decoder::new(&[compression(1, &[])])
                .unwrap_err()
                .contains("bzlib")
        );
        assert!(
            Decoder::new(&[compression(2, &[])])
                .unwrap_err()
                .contains("LZO")
        );
        assert!(Decoder::new(&[compression(4, &[])]).is_err());

        let mut gzip = GzEncoder::new(Vec::new(), Compression::best());
        gzip.write_all(b"frame").unwrap();
        let zlib_only = Decoder::new(&[compression(0, &[])]).unwrap();
        assert!(zlib_only.frame(&gzip.finish().unwrap()).is_err());
    }
}
