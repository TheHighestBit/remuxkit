use hevc_parser::hevc::{
    NAL_BLA_N_LP, NAL_BLA_W_LP, NAL_CRA_NUT, NAL_EOB_NUT, NAL_EOS_NUT, NAL_RADL_N, NAL_RADL_R,
    NAL_RASL_N, NAL_RASL_R, NALUnit,
};

use crate::dovi::Failure;

/// Finds the NAL units of an Annex B stream that is read a chunk at a time.
/// The callback gets the first three bytes after each start code. They are
/// the NAL header and the first byte of a slice's header. A unit of a
/// header alone passes a byte of the next start code as its third
#[derive(Default)]
pub(super) struct NalScanner {
    /// How many zero bytes came last
    zeros: usize,
    /// The bytes after the last start code, while there are fewer than
    /// three
    start: Option<Vec<u8>>,
}

impl NalScanner {
    pub(super) fn scan(&mut self, chunk: &[u8], mut nal: impl FnMut(&[u8])) {
        for &byte in chunk {
            if let Some(start) = &mut self.start {
                start.push(byte);
                if start.len() == 3 {
                    nal(start);
                    self.start = None;
                }
            }

            if byte == 1 && self.zeros >= 2 {
                self.start = Some(Vec::with_capacity(3));
            }

            self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
        }
    }
}

/// Where a count is among the leading pictures of the stream's first
/// picture
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FirstLeading {
    #[default]
    NoPictureYet,
    /// Among the leading pictures of the CRA or BLA picture that starts
    /// the stream
    Among,
    Past,
}

impl FirstLeading {
    /// Where a count is after a picture whose first slice is of NAL unit
    /// type `kind`. Leading pictures come before every other picture of
    /// their IRAP picture in decode order
    pub(crate) fn after_picture(self, kind: u8) -> FirstLeading {
        let leading = (NAL_RADL_N..=NAL_RASL_R).contains(&kind);
        let bla = (NAL_BLA_W_LP..=NAL_BLA_N_LP).contains(&kind);
        let cra = kind == NAL_CRA_NUT;
        match self {
            FirstLeading::NoPictureYet if bla || cra => FirstLeading::Among,
            FirstLeading::Among if leading => FirstLeading::Among,
            FirstLeading::NoPictureYet | FirstLeading::Among | FirstLeading::Past => {
                FirstLeading::Past
            }
        }
    }
}

/// The pictures of a stream counted in decode order, with the leading
/// pictures ffmpeg leaves out.
///
/// ffmpeg cannot decode the RASL pictures of a CRA or BLA picture that
/// starts the decode, and leaves them out without a word. The stream's
/// first picture starts the decode. So does a BLA picture, or a CRA
/// picture after an end of sequence or of the bitstream. Leading pictures
/// come before every other picture of their IRAP picture in decode order.
/// An AV1 stream has none
#[derive(Debug, Default)]
pub(crate) struct PictureCount {
    pub(crate) pictures: u64,
    /// The RASL pictures of the stream's first picture
    pub(crate) leading: u64,
    first_leading: FirstLeading,
    /// An end of sequence or of the bitstream came, so the next IRAP
    /// picture starts the decode anew
    after_end_of_sequence: bool,
    /// The index and the type, `CRA` or `BLA`, of the picture that started
    /// the decode anew in mid-stream. It is kept while its leading pictures
    /// may follow
    restart: Option<(u64, &'static str)>,
    /// What the feed's read of a Matroska file met and went on from
    pub(crate) read_warnings: Vec<String>,
}

impl PictureCount {
    /// Takes the next NAL unit by its first bytes. `name` is how a message
    /// names the track. A picture ffmpeg leaves out in mid-stream fails
    pub(super) fn nal(&mut self, start: &[u8], name: &str) -> Result<(), Failure> {
        let [first, second, ref rest @ ..] = *start else {
            return Ok(());
        };
        let kind = first >> 1;
        let layer = ((first & 1) << 5) | (second >> 3);
        if layer != 0 {
            return Ok(());
        }

        if matches!(kind, NAL_EOS_NUT | NAL_EOB_NUT) {
            self.after_end_of_sequence = true;
        }

        // first_slice_segment_in_pic_flag is the first bit of a slice header
        let starts_picture = rest
            .first()
            .is_some_and(|slice_start| slice_start & 0x80 != 0);
        if NALUnit::is_type_slice(kind) && starts_picture {
            self.picture(kind, name)?;
        }

        Ok(())
    }

    /// Counts the next temporal unit of an AV1 stream. The decoders give one
    /// picture a unit. A frame the unit hides gives none. A frame header
    /// with `show_existing_frame` gives the frame it shows
    pub(super) fn temporal_unit(&mut self) {
        self.pictures += 1;
    }

    /// Counts a picture whose first slice is of NAL unit type `kind`
    fn picture(&mut self, kind: u8, name: &str) -> Result<(), Failure> {
        let index = self.pictures;
        self.pictures += 1;
        let rasl = matches!(kind, NAL_RASL_N | NAL_RASL_R);
        let leading = rasl || matches!(kind, NAL_RADL_N | NAL_RADL_R);
        let bla = (NAL_BLA_W_LP..=NAL_BLA_N_LP).contains(&kind);
        let cra = kind == NAL_CRA_NUT;
        let starts_decode = bla || (cra && self.after_end_of_sequence);
        if (NAL_BLA_W_LP..=NAL_CRA_NUT).contains(&kind) {
            self.after_end_of_sequence = false;
        }

        let first_leading = self.first_leading;
        self.first_leading = first_leading.after_picture(kind);
        match first_leading {
            FirstLeading::NoPictureYet => {}
            FirstLeading::Among if rasl => self.leading += 1,
            FirstLeading::Among if leading => {}
            FirstLeading::Among | FirstLeading::Past => {
                if rasl && let Some((at, irap)) = self.restart {
                    return Err(Failure::Stream(format!(
                        "{name} has frames after a {irap} picture at frame {at} that cannot be \
                         decoded. Measuring does not handle them"
                    )));
                }

                if starts_decode {
                    self.restart = Some((index, if cra { "CRA" } else { "BLA" }));
                } else if !leading {
                    self.restart = None;
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hevc_parser::hevc::{NAL_IDR_W_RADL, NAL_TRAIL_R};

    use super::*;
    use crate::testing::annex_b;

    const IDR: u8 = NAL_IDR_W_RADL;
    const CRA: u8 = NAL_CRA_NUT;
    const BLA: u8 = NAL_BLA_W_LP;
    const TRAIL: u8 = NAL_TRAIL_R;
    const RASL: u8 = NAL_RASL_N;
    const RADL: u8 = NAL_RADL_N;
    const EOS: u8 = NAL_EOS_NUT;
    const EOB: u8 = NAL_EOB_NUT;

    /// The first bytes of a NAL unit of `kind` in layer 0. A slice starts
    /// its picture
    fn nal(kind: u8) -> [u8; 3] {
        [kind << 1, 1, 0x80]
    }

    /// The count of pictures whose first slices are of `kinds`
    fn count(kinds: &[u8]) -> Result<PictureCount, Failure> {
        let mut count = PictureCount::default();
        for &kind in kinds {
            count.nal(&nal(kind), "video #0")?;
        }

        Ok(count)
    }

    #[test]
    fn the_rasl_pictures_of_a_first_cra_are_counted_as_leading() {
        let counted = |kinds: &[u8]| {
            let count = count(kinds).unwrap();
            (count.pictures, count.leading)
        };

        assert_eq!(
            counted(&[IDR, RASL, TRAIL]),
            (3, 0),
            "an IDR has no RASL picture"
        );
        assert_eq!(counted(&[CRA, RASL, RASL, RADL, TRAIL, RASL]), (6, 2));
        assert_eq!(counted(&[BLA, RASL, TRAIL]), (3, 1));
        assert_eq!(counted(&[CRA, RASL]), (2, 1), "a stream may end among them");
        // a CRA in mid-stream has RASL pictures ffmpeg decodes
        assert_eq!(counted(&[IDR, TRAIL, CRA, RASL, TRAIL]), (5, 0));
    }

    #[test]
    fn a_rasl_picture_ffmpeg_leaves_out_in_mid_stream_fails() {
        let reason = |kinds: &[u8]| match count(kinds) {
            Err(Failure::Stream(reason)) => reason,
            counted => panic!("{counted:?}"),
        };

        let after_bla = reason(&[IDR, TRAIL, BLA, RASL, TRAIL]);
        assert!(
            after_bla.contains("a BLA picture at frame 2"),
            "{after_bla}"
        );
        for end in [EOS, EOB] {
            let after_end = reason(&[IDR, TRAIL, end, CRA, RASL]);
            assert!(
                after_end.contains("a CRA picture at frame 2"),
                "{after_end}"
            );
        }
        assert!(
            count(&[IDR, TRAIL, BLA, TRAIL, RASL]).is_ok(),
            "the BLA's leading pictures ended"
        );
    }

    #[test]
    fn a_bare_streams_units_are_found_across_its_chunks() {
        let stream = annex_b(&[
            &[0x40, 0x01, 0x0C],
            &[0x26, 0x01, 0xAF, 0x10],
            &[0x48, 0x01],
        ]);
        let mut found = Vec::new();
        let mut scanner = NalScanner::default();
        for chunk in stream.chunks(2) {
            scanner.scan(chunk, |start| found.push(start.to_vec()));
        }

        assert_eq!(
            found,
            [vec![0x40, 0x01, 0x0C], vec![0x26, 0x01, 0xAF]],
            "a unit of two bytes at the end has no third byte"
        );
    }
}
