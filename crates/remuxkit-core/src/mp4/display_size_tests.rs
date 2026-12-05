use std::fs::{self, File};
use std::io::Cursor;
use std::path::Path;

use muxkit::{MatroskaFile, ebml, id};

use super::entry::{MatroskaEntry, MediaFacts};
use super::movie::Movie;
use crate::testing::{
    self, H264Sps, Mp4File, Mp4Sample, Mp4Track, h264_pps, mp4_box, pasp, run_mkvmerge,
    visual_entry,
};

/// An H.264 configuration record of `sets`, each with a PPS of its own
fn avcc(sets: &[H264Sps]) -> Vec<u8> {
    let first = &sets[0];
    let count = sets.len() as u8;
    let mut record = vec![
        1,
        first.profile_idc,
        first.constraint_flags,
        first.level_idc,
        0xFF,
        0xE0 | count,
    ];
    let add = |record: &mut Vec<u8>, unit: &[u8]| {
        record.extend((unit.len() as u16).to_be_bytes());
        record.extend(unit);
    };
    for sps in sets {
        add(&mut record, &sps.nal());
    }
    record.push(count);
    for sps in sets {
        add(&mut record, &h264_pps(sps.id, sps.id, false));
    }

    record
}

/// An SPS numbered `id` of the ratio `aspect_ratio`, as `H264Sps` takes it
fn sps(id: u32, aspect_ratio: Option<(u8, (u16, u16))>) -> H264Sps {
    H264Sps {
        id,
        aspect_ratio,
        ..H264Sps::default()
    }
}

/// A file of one H.264 track of 1920 by 1080 pixels whose record holds
/// `sets`. Its `tkhd` states the size `tkhd`, where 0 by 0 is none
fn file_of(sets: &[H264Sps], tkhd: (u16, u16)) -> Vec<u8> {
    let entry = visual_entry(b"avc1", 1920, 1080, &[mp4_box(b"avcC", &avcc(sets))]);
    let samples = vec![Mp4Sample::new(&[0; 8], 1001); 2];
    let mut track = Mp4Track::new(1, b"vide", entry, 24000, samples);
    (track.width, track.height) = tkhd;

    Mp4File::new(vec![track]).bytes()
}

/// The display size the MP4 reader's entry of the only track of `bytes`
/// states
fn read_display_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let movie = Movie::read(&mut Cursor::new(bytes)).unwrap();
    let entry = MatroskaEntry::read(&movie, &movie.tracks[0], &mut Cursor::new(bytes)).unwrap();
    let MediaFacts::Video(video) = entry.media else {
        panic!("a picture");
    };

    video.display_size
}

/// The display size of the picture of the Matroska file `file`. `None`
/// where it is the pixel size, or where the file states none
fn written_display_size(file: &Path) -> Option<(u32, u32)> {
    let read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let video = read.tracks()[0].child(id::VIDEO).unwrap().to_vec();
    let fields = ebml::children(&video).unwrap();
    let field = |field_id| ebml::uint_child(&fields, field_id).unwrap();
    let pixels = (field(id::PIXEL_WIDTH), field(id::PIXEL_HEIGHT));
    let shown = (field(id::DISPLAY_WIDTH), field(id::DISPLAY_HEIGHT));
    let size = |(width, height): (Option<u64>, Option<u64>)| Some((width? as u32, height? as u32));

    size(shown).filter(|_| shown != pixels)
}

/// Runs with mkvmerge in tools/. Where `tkhd` states no size, or the
/// pixel size, the display size of an H.264 picture of an MP4 file is the
/// one mkvmerge gives it from the aspect ratios the SPSs of its record
/// state. mkvmerge takes the first SPS that states a ratio it knows: past
/// an SPS without one, and past one of a reserved idc, but not past one
/// whose ratio is unspecified. A `tkhd` of another size than the pixels'
/// comes before any ratio
#[test]
fn an_h264_record_shows_the_picture_at_the_size_mkvmerge_gives_it() {
    let Some(mkvmerge) = testing::dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let without_vui = H264Sps {
        vui: false,
        ..sps(0, None)
    };
    let wide = |id| sps(id, Some((14, (0, 0))));
    let cases = [
        ("4:3", vec![wide(0)], (0, 0)),
        ("3:4", vec![sps(0, Some((255, (3, 4))))], (0, 0)),
        ("square", vec![sps(0, Some((1, (0, 0))))], (0, 0)),
        ("unspecified", vec![sps(0, Some((0, (0, 0))))], (0, 0)),
        ("none", vec![sps(0, None)], (0, 0)),
        ("none, 4:3", vec![sps(0, None), wide(1)], (0, 0)),
        ("no VUI, 4:3", vec![without_vui, wide(1)], (0, 0)),
        (
            "reserved, 4:3",
            vec![sps(0, Some((200, (0, 0)))), wide(1)],
            (0, 0),
        ),
        (
            "unspecified, 4:3",
            vec![sps(0, Some((0, (0, 0)))), wide(1)],
            (0, 0),
        ),
        ("4:3 in a tkhd of the pixels", vec![wide(0)], (1920, 1080)),
        ("4:3 in a tkhd of its own", vec![wide(0)], (2400, 1080)),
    ];

    let mut shown = Vec::new();
    for (case, sets, tkhd) in cases {
        let bytes = file_of(&sets, tkhd);
        let source = dir.path().join("in.mp4");
        fs::write(&source, &bytes).unwrap();
        let model = dir.path().join("mkvmerge.mkv");
        let text = |path: &Path| path.to_string_lossy().into_owned();
        run_mkvmerge(&mkvmerge, &["-q", "-o", &text(&model), &text(&source)]);

        let expected = written_display_size(&model);
        assert_eq!(read_display_size(&bytes), expected, "{case}");
        shown.push(expected);
    }

    // mkvmerge widens 1920 pixels by 4:3, and heightens 1080 by 4:3. A
    // tkhd of its own size comes first
    assert_eq!(shown[0], Some((2560, 1080)));
    assert_eq!(shown[1], Some((1920, 1440)));
    assert_eq!(shown[9..], [Some((2560, 1080)), Some((2400, 1080))]);
}

/// The display size the MP4 reader's entry states of a picture of the
/// sample entry `entry`, in a track whose `tkhd` states the size `tkhd`.
/// 0 by 0 is none
fn shown_by_entry(entry: Vec<u8>, tkhd: (u16, u16)) -> Option<(u32, u32)> {
    let samples = vec![Mp4Sample::new(&[0; 8], 1001); 2];
    let mut track = Mp4Track::new(1, b"vide", entry, 24000, samples);
    (track.width, track.height) = tkhd;

    read_display_size(&Mp4File::new(vec![track]).bytes())
}

/// Sample entries of 320 by 240 pixels whose stream states no shape, each
/// with `boxes` behind its codec's own: MJPEG, HEVC, VP9, ProRes, and H.264
/// of an SPS without an aspect ratio
fn entries_of_no_stated_shape(boxes: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let behind = |own: Vec<u8>| [vec![own], boxes.to_vec()].concat();
    let hevc = behind(mp4_box(b"hvcC", &[1; 23]));
    let h264 = behind(mp4_box(b"avcC", &avcc(&[sps(0, None)])));

    vec![
        visual_entry(b"jpeg", 320, 240, boxes),
        visual_entry(b"hvc1", 320, 240, &hevc),
        visual_entry(b"vp09", 320, 240, boxes),
        visual_entry(b"apcn", 320, 240, boxes),
        visual_entry(b"avc1", 320, 240, &h264),
    ]
}

/// A picture whose `tkhd` and stream state no shape is shown at the shape
/// its `pasp` states, for every codec. A `tkhd` of the pixels' size states
/// no shape. A `pasp` wider than square widens the picture, and a narrower
/// one heightens it, each to the nearest pixel. 320 by 240 pixels of 4:3
/// show at 426.67, so 427, by 240. Of 40:33 they show at 387.88, so 388, by
/// 240. Of 3:4 they show at 320 by 320
#[test]
fn a_picture_whose_tkhd_and_stream_state_no_shape_takes_the_shape_of_its_pasp() {
    for (spacings, shown) in [
        ((4, 3), (427, 240)),
        ((40, 33), (388, 240)),
        ((3, 4), (320, 320)),
    ] {
        for tkhd in [(0, 0), (320, 240)] {
            for entry in entries_of_no_stated_shape(&[pasp(spacings.0, spacings.1)]) {
                let fourcc = String::from_utf8_lossy(&entry[4..8]).into_owned();
                let size = shown_by_entry(entry, tkhd);
                assert_eq!(size, Some(shown), "{fourcc} {spacings:?} {tkhd:?}");
            }
        }
    }
}

/// A `pasp` of equal spacings states square pixels, and one with a 0 in it
/// states no shape. Beside a stream that states no shape, the picture
/// shows at its pixels' size
#[test]
fn a_pasp_of_equal_spacings_or_with_a_0_leaves_the_pixels_square() {
    for spacings in [(1, 1), (3, 3), (0, 1), (4, 0), (0, 0)] {
        for entry in entries_of_no_stated_shape(&[pasp(spacings.0, spacings.1)]) {
            let fourcc = String::from_utf8_lossy(&entry[4..8]).into_owned();
            let size = shown_by_entry(entry, (0, 0));
            assert_eq!(size, None, "{fourcc} {spacings:?}");
        }
    }
}

/// A `pasp` whose shape puts a side of the picture past 32 bits gives no
/// display size. 320 by 240 pixels of 4294967295:1 would show 1374389534400
/// pixels wide, and of 1:4294967295 as many high
#[test]
fn a_pasp_whose_size_passes_32_bits_gives_no_display_size() {
    for spacings in [(u32::MAX, 1), (1, u32::MAX)] {
        for entry in entries_of_no_stated_shape(&[pasp(spacings.0, spacings.1)]) {
            let fourcc = String::from_utf8_lossy(&entry[4..8]).into_owned();
            let size = shown_by_entry(entry, (0, 0));
            assert_eq!(size, None, "{fourcc} {spacings:?}");
        }
    }
}

/// A `tkhd` of another size than the pixels' states the shape. A `pasp`
/// beside it changes nothing
#[test]
fn a_tkhd_that_states_a_shape_comes_before_a_pasp() {
    for entry in entries_of_no_stated_shape(&[pasp(3, 4)]) {
        let fourcc = String::from_utf8_lossy(&entry[4..8]).into_owned();
        assert_eq!(
            shown_by_entry(entry, (400, 240)),
            Some((400, 240)),
            "{fourcc}"
        );
    }
}

/// A `pasp` overrides the shape the codec's own structures state
/// (ISO/IEC 14496-12, 12.1.4). Beside an H.264 SPS of 4:3 or of square
/// pixels, a `pasp` of 3:4 shows 320 by 240 pixels at 320 by 320. A `pasp`
/// of 1:1 beside an SPS of 4:3 shows them square. A `pasp` with a 0 in it
/// states no shape, and the SPS's 4:3 shows them at 426.67, so 427, by 240
#[test]
fn a_pasp_comes_before_the_shape_an_h264_sps_states() {
    let entry = |idc: u8, spacings: Option<(u32, u32)>| {
        let record = avcc(&[sps(0, Some((idc, (0, 0))))]);
        let mut boxes = vec![mp4_box(b"avcC", &record)];
        boxes.extend(spacings.map(|(across, down)| pasp(across, down)));
        visual_entry(b"avc1", 320, 240, &boxes)
    };
    // aspect_ratio_idc 14 is 4:3, and 1 is square (H.264, table E-1)
    let (four_by_three, square) = (14, 1);

    let shown = |idc, spacings| shown_by_entry(entry(idc, spacings), (0, 0));
    assert_eq!(shown(four_by_three, Some((3, 4))), Some((320, 320)));
    assert_eq!(shown(square, Some((3, 4))), Some((320, 320)));
    assert_eq!(shown(four_by_three, Some((1, 1))), None);
    for zero in [(0, 1), (4, 0)] {
        assert_eq!(
            shown(four_by_three, Some(zero)),
            Some((427, 240)),
            "{zero:?}"
        );
    }
    assert_eq!(shown(four_by_three, None), Some((427, 240)));
}
