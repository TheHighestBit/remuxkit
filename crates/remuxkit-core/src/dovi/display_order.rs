use hevc_parser::HevcParser;
use hevc_parser::hevc::{NAL_BLA_W_LP, NAL_CRA_NUT};

use super::{Failure, Nal, Unit};

/// A unit's number in decode order and in display order, both counted
/// from 0
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Placed {
    pub(crate) decoded: u64,
    pub(crate) display: u64,
}

/// Display numbers from Matroska block timestamps.
///
/// A segment runs from one IRAP access unit to the next. When the next
/// segment starts, the units of the last one are numbered in timestamp
/// order. hevc_parser numbers the frames of a bare stream the same way, by
/// their picture order count
#[derive(Debug, Default)]
pub(crate) struct Timestamps {
    /// The decode number and timestamp of each unit since the last IRAP unit
    segment: Vec<(u64, u64)>,
    decoded: u64,
    displayed: u64,
}

impl Timestamps {
    /// The next access unit in decode order. Returns the units whose display
    /// numbers are now known
    pub(crate) fn push(&mut self, timestamp: u64, irap: bool) -> Vec<Placed> {
        let placed = if irap { self.close() } else { Vec::new() };
        self.segment.push((self.decoded, timestamp));
        self.decoded += 1;

        placed
    }

    /// The units still waiting, once the stream has ended
    pub(crate) fn finish(&mut self) -> Vec<Placed> {
        self.close()
    }

    fn close(&mut self) -> Vec<Placed> {
        self.segment.sort_by_key(|&(_, timestamp)| timestamp);
        let first = self.displayed;
        self.displayed += self.segment.len() as u64;

        self.segment
            .drain(..)
            .zip(first..)
            .map(|((decoded, _), display)| Placed { decoded, display })
            .collect()
    }
}

/// The display number of each access unit by decode number. `order` holds
/// the decode number of the unit shown at each display number
pub(crate) fn display_numbers(order: &[usize]) -> Vec<u64> {
    let mut display = vec![0; order.len()];
    for (shown, &decoded) in order.iter().enumerate() {
        display[decoded] = shown as u64;
    }

    display
}

/// The type in the header of the HEVC unit `nal`. `None` for an empty unit
pub(crate) fn nal_type(nal: Nal) -> Option<u8> {
    nal.first().map(|header| header >> 1 & 0x3F)
}

/// Whether an access unit is an IRAP picture: it has a base-layer slice of
/// type BLA, IDR or CRA. hevc_parser starts a segment at the same slices
pub(crate) fn is_irap(nals: Unit) -> bool {
    nals.iter().any(|nal| match nal {
        [first, second, ..] => {
            let layer = ((first & 1) << 5) | (second >> 3);
            layer == 0 && (NAL_BLA_W_LP..=NAL_CRA_NUT).contains(&(first >> 1))
        }
        _ => false,
    })
}

/// The frames hevc_parser has numbered in display order since the last
/// call. `seen` counts the frames returned before.
///
/// The parser numbers a segment at each IRAP slice, and the last segment
/// when the stream is finished. It does so only with `parse_nals` enabled.
///
/// The parser keeps a picture order count unsigned. A count below zero
/// wraps to a huge number and sorts its frame last, so such a frame fails
/// the pass. Leading pictures before an IDR have one, and so does a stream
/// cut at a CRA
pub(crate) fn presented(parser: &HevcParser, seen: &mut usize) -> Result<Vec<Placed>, Failure> {
    let frames = &parser.ordered_frames()[*seen..];
    *seen += frames.len();

    frames
        .iter()
        .map(|frame| {
            if frame.first_slice.output_picture_number > i64::MAX as u64 {
                return Err(Failure::Stream(format!(
                    "frame {} in stream order has a negative picture order count: remux the \
                     stream into Matroska first",
                    frame.decoded_number
                )));
            }

            Ok(Placed {
                decoded: frame.decoded_number,
                display: frame.presentation_number,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{BufReader, BufWriter};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;

    use hevc_parser::hevc::NALUnit;
    use hevc_parser::io::IoProcessor;

    use super::super::CHUNK;
    use super::super::bare_hevc;
    use super::super::convert::Pass;
    use super::super::matroska;
    use super::super::source::Source;
    use super::super::writer::AnnexBWriter;
    use super::*;
    use crate::testing::{Nal, Unit, dolby_vision_fixture, matroska_hevc_timed};

    const AUD: Nal = &[0x46, 0x01, 0x50];
    const IDR: Nal = &[0x26, 0x01, 0xAF];
    const CRA: Nal = &[0x2A, 0x01, 0xAF];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0];
    const RASL: Nal = &[0x10, 0x01, 0xD0];

    /// Each unit's display number, in decode order
    fn displays(mut placed: Vec<Placed>) -> Vec<u64> {
        placed.sort_by_key(|p| p.decoded);
        placed.iter().map(|p| p.display).collect()
    }

    /// The display numbers of units given as `(timestamp, irap)` in decode
    /// order
    fn ordered(units: &[(u64, bool)]) -> Vec<u64> {
        let mut timestamps = Timestamps::default();
        let mut placed: Vec<Placed> = units
            .iter()
            .flat_map(|&(timestamp, irap)| timestamps.push(timestamp, irap))
            .collect();
        placed.extend(timestamps.finish());

        displays(placed)
    }

    /// The display numbers of a Matroska file's track, by its timestamps
    fn by_timestamps(path: &Path) -> Vec<Placed> {
        let mut source = Source::open(path, None).unwrap();
        let mut timestamps = Timestamps::default();
        let mut placed = Vec::new();
        while let Some(block) = source.next().unwrap() {
            placed.extend(timestamps.push(block.timestamp, is_irap(&block.nals)));
        }
        placed.extend(timestamps.finish());

        placed
    }

    #[test]
    fn a_segment_is_numbered_by_timestamp_once_the_next_one_starts() {
        let mut timestamps = Timestamps::default();
        // I P B B in the file, shown as I B B P
        assert!(timestamps.push(0, true).is_empty());
        assert!(timestamps.push(120, false).is_empty());
        assert!(timestamps.push(40, false).is_empty());
        assert!(timestamps.push(80, false).is_empty());
        assert_eq!(displays(timestamps.push(160, true)), [0, 3, 1, 2]);
        assert_eq!(
            timestamps.finish(),
            [Placed {
                decoded: 4,
                display: 4
            }]
        );
    }

    #[test]
    fn leading_pictures_after_an_irap_are_shown_before_it() {
        // IDR P B, then a CRA whose two RASL pictures follow it in the file
        // and are shown before it
        let units = [
            (0, true),
            (80, false),
            (40, false),
            (200, true),
            (120, false),
            (160, false),
            (280, false),
            (240, false),
        ];
        assert_eq!(ordered(&units), [0, 2, 1, 5, 3, 4, 7, 6]);

        // the same as ranking every timestamp at once
        let mut decode_numbers: Vec<usize> = (0..units.len()).collect();
        decode_numbers.sort_by_key(|&n| units[n].0);
        let mut ranks = vec![0; units.len()];
        for (display, decoded) in decode_numbers.into_iter().enumerate() {
            ranks[decoded] = display as u64;
        }
        assert_eq!(ordered(&units), ranks);
    }

    #[test]
    fn an_irap_is_a_base_layer_bla_idr_or_cra_slice() {
        assert!(is_irap(&[AUD, IDR]));
        assert!(is_irap(&[CRA]));
        assert!(is_irap(&[&[0x20, 0x01, 0xAF]]), "BLA");
        assert!(!is_irap(&[AUD, TRAIL, RASL]));
        assert!(!is_irap(&[&[0x2B, 0x09, 0xAF]]), "a CRA in layer 33");
        assert!(!is_irap(&[&[0x2A]]));
    }

    #[test]
    fn a_matroska_track_is_ordered_by_its_block_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        let blocks: &[(i16, Unit)] = &[
            (0, &[AUD, IDR]),
            (80, &[AUD, TRAIL]),
            (40, &[AUD, TRAIL]),
            (200, &[AUD, CRA]),
            (120, &[AUD, RASL]),
            (160, &[AUD, RASL]),
        ];
        std::fs::write(&path, matroska_hevc_timed(&[], blocks)).unwrap();

        assert_eq!(displays(by_timestamps(&path)), [0, 2, 1, 5, 3, 4]);
    }

    /// Collects the frames hevc_parser numbers
    struct Parsed {
        input: PathBuf,
        seen: usize,
        placed: Vec<Placed>,
    }

    impl IoProcessor for Parsed {
        fn input(&self) -> &PathBuf {
            &self.input
        }

        fn update_progress(&mut self, _delta: u64) {}

        fn process_nals(
            &mut self,
            parser: &HevcParser,
            _nals: &[NALUnit],
            _chunk: &[u8],
        ) -> anyhow::Result<()> {
            let placed = presented(parser, &mut self.seen).map_err(|f| anyhow::anyhow!("{f:?}"))?;
            self.placed.extend(placed);
            Ok(())
        }

        fn finalize(&mut self, parser: &HevcParser) -> anyhow::Result<()> {
            let placed = presented(parser, &mut self.seen).map_err(|f| anyhow::anyhow!("{f:?}"))?;
            self.placed.extend(placed);
            Ok(())
        }
    }

    /// The second clip's groups of pictures are open. Set
    /// `REMUXKIT_DV_CLIP` to a Matroska file to test on it instead
    #[test]
    fn the_timestamps_give_the_order_hevc_parser_gives_the_bare_stream() {
        let clips = match std::env::var_os("REMUXKIT_DV_CLIP") {
            Some(film) => vec![PathBuf::from(film)],
            None => ["p7-fel.mkv", "p81-hdr10plus.mkv"]
                .map(dolby_vision_fixture)
                .to_vec(),
        };
        for clip in clips {
            let from_parser = displays(parsed_bare(&clip));
            assert!(!from_parser.is_empty());
            assert_eq!(
                from_parser,
                displays(by_timestamps(&clip)),
                "{}",
                clip.display()
            );
        }
    }

    /// The frames of the Matroska file `clip`, as hevc_parser numbers them in
    /// its stream written bare
    fn parsed_bare(clip: &Path) -> Vec<Placed> {
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("bare.hevc");
        let out = AnnexBWriter(BufWriter::new(File::create(&bare).unwrap()));
        let pass = Pass::new(out, None, None);
        let (_, out) =
            matroska::matroska(clip, None, pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        out.finish().unwrap();

        let mut parsed = Parsed {
            input: bare.clone(),
            seen: 0,
            placed: Vec::new(),
        };
        let mut reader = BufReader::with_capacity(CHUNK, File::open(&bare).unwrap());
        bare_hevc::split(&mut reader, &mut parsed, true).unwrap();

        parsed.placed
    }
}
