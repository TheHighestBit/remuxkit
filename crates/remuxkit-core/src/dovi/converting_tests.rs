//! The pass that the mux drives over the frames of a converted track. A
//! pass that writes metadata files into HEVC frames gives each frame the
//! entry of its place in display order, so it holds the frames since the
//! last IRAP access unit until their places are known. The entries a test
//! expects are worked out by hand from the frames' times

use std::path::Path;

use muxkit::FrameBuf;

use super::{Conversion, Converting, Failure, Nal, NalBuf, StreamFormat};
use crate::spec::{DolbyVision, RpuSource};
use crate::testing::av1::rpu_of_more_than_512_bytes;
use crate::testing::{
    hdr10plus_frame, hdr10plus_json, hdr10plus_sei, hevc_frame, hvcc, reading_pass, rpu_file_of,
};

// hand-made units: each header names its type, the rest is filler
const AUD: Nal = &[0x46, 0x01, 0x50];
const VPS: Nal = &[0x40, 0x01, 0x0C];
const SPS: Nal = &[0x42, 0x01, 0x01];
const PPS: Nal = &[0x44, 0x01, 0xC0];
const IDR: Nal = &[0x26, 0x01, 0xAF];
const TRAIL: Nal = &[0x02, 0x01, 0xD0];

/// The metadata files a pass writes into the frames, each by its entries
struct Files {
    rpus: Option<Vec<NalBuf>>,
    /// The AverageRGB of each entry of the HDR10+ file
    hdr10plus: Option<Vec<u32>>,
}

impl Files {
    /// An RPU file of `count` entries, each of its own L1 average
    fn rpus(count: usize) -> Option<Vec<NalBuf>> {
        Some((0..count).map(rpu_of_more_than_512_bytes).collect())
    }

    /// An HDR10+ file of `count` entries, entry `n` of AverageRGB `n + 1`
    fn hdr10plus(count: u32) -> Option<Vec<u32>> {
        Some((1..=count).collect())
    }

    /// The pass over track 1 of a Matroska file that writes these files
    /// into the frames. The files are written into `dir`
    fn writing(&self, dir: &Path) -> Conversion {
        let mut conversion = reading_pass(dir.join("in.mkv"), StreamFormat::Matroska, Some(1));
        if let Some(rpus) = &self.rpus {
            let path = dir.join("in.bin");
            std::fs::write(&path, rpu_file_of(rpus)).unwrap();
            conversion.dolby_vision = Some(DolbyVision {
                source: RpuSource::File(path.clone()),
                ..DolbyVision::default()
            });
            conversion.rpu_in = Some(path);
        }
        if let Some(averages) = &self.hdr10plus {
            let path = dir.join("in.json");
            let frames: Vec<String> = averages.iter().copied().map(hdr10plus_frame).collect();
            std::fs::write(&path, hdr10plus_json(&frames)).unwrap();
            conversion.hdr10plus_in = Some(path);
        }

        conversion
    }

    /// The frame of `slice` with entry `entry` of each file. The HDR10+ SEI
    /// goes ahead of the slice, and the RPU after it
    fn frame_with_entry(&self, slice: Nal, entry: usize) -> FrameBuf {
        let sei = (self.hdr10plus.as_ref()).map(|averages| hdr10plus_sei(averages[entry]));
        let rpu = self.rpus.as_ref().map(|rpus| rpus[entry].clone());
        let units = [Some(AUD), sei.as_deref(), Some(slice), rpu.as_deref()];
        let units: Vec<Nal> = units.into_iter().flatten().collect();

        hevc_frame(&units)
    }
}

/// The pass of `conversion` over an HEVC track whose units follow lengths
/// of four bytes
fn begun(conversion: &Conversion) -> Converting {
    let injection = conversion.read_injection().unwrap();
    let record = hvcc(&[VPS, SPS, PPS]);
    let codec_id = b"V_MPEGH/ISO/HEVC";

    Converting::begin(conversion, injection, "0", Some(codec_id), Some(&record)).unwrap()
}

/// A frame of `slice`, and its time in milliseconds
type Timed = (Nal<'static>, u64);

/// Gives `converting` the frames of `timed` in their order. Returns each
/// frame it gives back: the place among `timed` of the frame it was given
/// last, then the frame's decode number and the frame
fn given_back(converting: &mut Converting, timed: &[Timed]) -> Vec<(usize, u64, FrameBuf)> {
    let mut back = Vec::new();
    for (taken, (slice, time)) in timed.iter().enumerate() {
        let frame = hevc_frame(&[AUD, slice]);
        converting.frame(taken as u64, *time, &frame).unwrap();
        back.extend((converting.take()).map(|(decoded, frame)| (taken, decoded, frame)));
    }

    back
}

/// Two groups of four frames, each shown as 0, 3, 1, 2
const TWO_GROUPS: [Timed; 8] = [
    (IDR, 0),
    (TRAIL, 120),
    (TRAIL, 40),
    (TRAIL, 80),
    (IDR, 160),
    (TRAIL, 280),
    (TRAIL, 200),
    (TRAIL, 240),
];

/// A pass that writes an RPU file of eight entries over eight frames gives
/// the frames of the last group back as it takes the eighth, ahead of
/// `finish`. They are the frames `finish` gives back of the group a track
/// ends with. Each holds the entry of its place in display order. The
/// first group comes back as the second group's IDR is taken. `finish`
/// then gives no frame back
#[test]
fn the_last_group_comes_back_at_the_last_frame_the_files_hold_an_entry_for() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files {
        rpus: Files::rpus(8),
        hdr10plus: None,
    };
    let mut converting = begun(&files.writing(dir.path()));

    let back = given_back(&mut converting, &TWO_GROUPS);
    let shown_at = [0, 3, 1, 2, 4, 7, 5, 6];
    let expected: Vec<(usize, u64, FrameBuf)> = (TWO_GROUPS.iter().zip(shown_at).enumerate())
        .map(|(decoded, ((slice, _), entry))| {
            let taken = if decoded < 4 { 4 } else { 7 };
            (taken, decoded as u64, files.frame_with_entry(slice, entry))
        })
        .collect();
    assert_eq!(back, expected);

    let (_, mut held) = converting.finish().unwrap();
    assert_eq!(held.take().count(), 0, "finish gives no frame back");
}

/// Seven frames: a group of four shown as 0, 3, 1, 2 from 0 ms, then an
/// IDR at 160 ms, a frame at 280 ms and one at 200 ms
const SEVEN_FRAMES: [Timed; 7] = [
    (IDR, 0),
    (TRAIL, 120),
    (TRAIL, 40),
    (TRAIL, 80),
    (IDR, 160),
    (TRAIL, 280),
    (TRAIL, 200),
];

/// A track of one frame more than the metadata files hold entries for
/// fails by the count's name, wherever its last frame is shown: as a new
/// IDR, or ahead of, among or after the frames of the last group. The pass
/// gives the first seven frames back as it takes the seventh, each with the
/// entry of its place among them. It never gives the eighth frame back.
/// Where two files hold other counts, the file of fewer entries counts, and
/// the failure names it. Where they hold as many, it names the RPU file
#[test]
fn a_frame_past_the_entries_of_the_files_fails_wherever_it_is_shown() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            Files {
                rpus: Files::rpus(7),
                hdr10plus: None,
            },
            "the RPU file has 7 RPUs, the stream has more frames",
        ),
        (
            Files {
                rpus: None,
                hdr10plus: Files::hdr10plus(7),
            },
            "the HDR10+ file has 7 entries, the stream has more frames",
        ),
        (
            Files {
                rpus: Files::rpus(8),
                hdr10plus: Files::hdr10plus(7),
            },
            "the HDR10+ file has 7 entries, the stream has more frames",
        ),
        (
            Files {
                rpus: Files::rpus(7),
                hdr10plus: Files::hdr10plus(8),
            },
            "the RPU file has 7 RPUs, the stream has more frames",
        ),
        (
            Files {
                rpus: Files::rpus(7),
                hdr10plus: Files::hdr10plus(7),
            },
            "the RPU file has 7 RPUs, the stream has more frames",
        ),
    ];
    let last_frames: [Timed; 5] = [
        (IDR, 300),
        (TRAIL, 140),
        (TRAIL, 180),
        (TRAIL, 240),
        (TRAIL, 320),
    ];
    let shown_at = [0, 3, 1, 2, 4, 6, 5];

    for (files, failure) in cases {
        let expected: Vec<(usize, u64, FrameBuf)> = (SEVEN_FRAMES.iter().zip(shown_at).enumerate())
            .map(|(decoded, ((slice, _), entry))| {
                let taken = if decoded < 4 { 4 } else { 6 };
                (taken, decoded as u64, files.frame_with_entry(slice, entry))
            })
            .collect();
        for (slice, time) in last_frames {
            let mut converting = begun(&files.writing(dir.path()));
            let back = given_back(&mut converting, &SEVEN_FRAMES);
            assert_eq!(back, expected, "{failure}, the last at {time} ms");

            let past = converting.frame(7, time, &hevc_frame(&[AUD, slice]));
            match past {
                Err(Failure::Stream(reason)) => assert_eq!(reason, failure, "at {time} ms"),
                other => panic!("the last at {time} ms: {other:?}"),
            }
            assert_eq!(converting.take().count(), 0, "{failure}, at {time} ms");
        }
    }
}
