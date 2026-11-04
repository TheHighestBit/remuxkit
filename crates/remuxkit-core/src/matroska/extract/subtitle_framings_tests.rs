use super::test_streams::{
    Case, assert_cases_match_goldens, compressed, entry, extracted, laced, record_goldens, zlib,
};
use super::text::write_lines;
use crate::matroska::id;
use crate::testing::{Element, block_group, cluster, simple_block};

/// The track type of subtitles
const SUBTITLES: u64 = 17;

/// A BlockGroup of `track` holding `frame` for `duration` ticks
fn cue(track: u64, timecode: i16, frame: &[u8], duration: u64) -> Element {
    block_group(
        track,
        timecode,
        frame,
        vec![Element::uint(id::BLOCK_DURATION, duration)],
    )
}

/// A BlockGroup of `track` with `addition` as its BlockAdditional
fn cue_with_addition(
    track: u64,
    timecode: i16,
    frame: &[u8],
    duration: u64,
    addition: &[u8],
) -> Element {
    let more = Element::Master(
        id::BLOCK_MORE,
        vec![
            Element::uint(id::BLOCK_ADD_ID, 1),
            Element::Data(id::BLOCK_ADDITIONAL, addition.to_vec()),
        ],
    );
    block_group(
        track,
        timecode,
        frame,
        vec![
            Element::uint(id::BLOCK_DURATION, duration),
            Element::Master(id::BLOCK_ADDITIONS, vec![more]),
        ],
    )
}

fn codec_private(data: &[u8]) -> Element {
    Element::Data(id::CODEC_PRIVATE, data.to_vec())
}

/// Cues without a duration ended by the next, CRs, an empty cue, lacing
/// with a DefaultDuration, and hours
fn srt_case() -> Case {
    let entries = vec![
        entry(1, SUBTITLES, "S_TEXT/UTF8", Vec::new()),
        entry(
            2,
            SUBTITLES,
            "S_TEXT/UTF8",
            vec![Element::uint(id::DEFAULT_DURATION, 500_000_000)],
        ),
        entry(3, SUBTITLES, "S_TEXT/ASCII", Vec::new()),
    ];
    let lace = [b"first lace".to_vec(), b"second\r\nlace".to_vec()];
    let first = cluster(
        0,
        vec![
            simple_block(1, 1000, b"no duration\r\nCRLF"),
            cue(1, 3000, b"with duration\r\r\nx", 700),
            cue(1, 4000, b"", 100),
            simple_block(1, 5000, b"after an empty one"),
            laced(2, 100, 0x02, &lace),
            cue(3, 200, b"ascii", 300),
        ],
    );
    let second = cluster(30_000, vec![cue(1, 1, b"ends the one before", 1500)]);
    let late = cluster(3_725_000, vec![cue(1, 123, b"an hour in", 2345)]);

    Case {
        name: "srt",
        entries,
        clusters: vec![first, second, late],
        outputs: vec![(1, "srt.srt"), (2, "srt-laced.srt"), (3, "srt-ascii.srt")],
    }
}

/// Equal and bad ReadOrders, a frame of too few fields, a Format line
/// without Text, a CodecPrivate with a BOM and CRLFs and a section after
/// its Events, and CodecPrivates without Events
fn ssa_case() -> Case {
    let ass_private = "\u{feff}[Script Info]\r\nTitle: x\r\n\r\n[V4+ Styles]\r\nStyle: a\r\n\r\n\
        [Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect\r\n\
        \r\n[Fonts]\r\nfontname: f.ttf\r\n";
    let bare_private = b"[Script Info]\nTitle: y\n";
    let entries = vec![
        entry(
            1,
            SUBTITLES,
            "S_TEXT/ASS",
            vec![codec_private(ass_private.as_bytes())],
        ),
        entry(
            2,
            SUBTITLES,
            "S_TEXT/SSA",
            vec![codec_private(bare_private)],
        ),
        entry(3, SUBTITLES, "S_ASS", vec![codec_private(bare_private)]),
    ];
    let blocks = vec![
        cue(1, 2000, b"2,0,a,,0,0,0,,second", 1000),
        cue(1, 1000, b"1,0,a,,0,0,0,,first, with, commas", 1234),
        cue(1, 3000, b"1,5,a", 10),
        cue(1, 4000, b" 3,0,a,,0,0,0,,a space before the ReadOrder", 10),
        cue(1, 5000, b"x,0,a,,0,0,0,,no ReadOrder", 10),
        cue(2, 0, b"0,,a,,0,0,0,,ssa", 3_725_678),
        cue(3, 0, b"0,0,a,,0,0,0,,s_ass", 10),
    ];

    Case {
        name: "ssa",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "ssa.ass"), (2, "ssa.ssa"), (3, "ssa-s_ass.ass")],
    }
}

/// Additions of settings, an identifier and comment blocks, CRLFs, an
/// embedded timestamp, a cue without a duration, and hours
fn webvtt_case() -> Case {
    let entries = vec![entry(
        1,
        SUBTITLES,
        "S_TEXT/WEBVTT",
        vec![codec_private(b"WEBVTT\r\n\r\nNOTE x\r\n\r\n\r\n")],
    )];
    let addition = b"align:start  \nlabel\nNOTE c1\n\nNOTE c2\n\n";
    let first = cluster(
        0,
        vec![
            cue_with_addition(1, 1000, b"a\r\n<00:00:00.250>b\r\n", 1500, addition),
            cue(1, 3000, b"no additions", 1000),
            cue_with_addition(1, 5000, b"only an identifier", 1000, b"\nlbl"),
            simple_block(1, 7000, b"no duration"),
        ],
    );
    let late = cluster(3_600_000, vec![cue(1, 1, b"an hour in", 1999)]);

    Case {
        name: "webvtt",
        entries,
        clusters: vec![first, late],
        outputs: vec![(1, "webvtt.vtt")],
    }
}

/// A PGS segment of `kind` holding `data`
fn segment(kind: u8, data: &[u8]) -> Vec<u8> {
    [&[kind][..], &(data.len() as u16).to_be_bytes(), data].concat()
}

/// Two segments in a block, bytes after the last, a segment longer than
/// its block, zlib, and a time past 32 bits at 90 kHz
fn pgs_case() -> Case {
    let entries = vec![
        entry(1, SUBTITLES, "S_HDMV/PGS", Vec::new()),
        entry(2, SUBTITLES, "S_HDMV/PGS", vec![compressed(1, 0, &[])]),
    ];
    let two = [segment(0x16, &[1; 11]), segment(0x80, &[])].concat();
    let trailing = [segment(0x14, &[2; 4]), vec![0x99, 0x98]].concat();
    let longer = [&[0x15, 0x00, 0x20][..], &[3; 5]].concat();
    let first = cluster(
        0,
        vec![
            simple_block(1, 1000, &two),
            simple_block(1, 2000, &trailing),
            simple_block(1, 3000, &longer),
            simple_block(2, 1500, &zlib(&two)),
        ],
    );
    let late = cluster(
        48 * 3_600_000,
        vec![simple_block(1, 0, &segment(0x80, &[]))],
    );

    Case {
        name: "pgs",
        entries,
        clusters: vec![first, late],
        outputs: vec![(1, "pgs.sup"), (2, "pgs-zlib.sup")],
    }
}

/// An SPU of `pixels` bytes of picture. Its first control sequence starts
/// the display. Its second stops it `stop` dates later
pub(super) fn spu(stop: u16, pixels: usize) -> Vec<u8> {
    let picture = (0..pixels).map(|i| ((i * 7 + 1) % 256).max(1) as u8);
    let control = 4 + pixels;
    let second_at = (control + 9) as u16;
    let mut body: Vec<u8> = picture.collect();
    // the date 0, the next sequence, start display, a palette, the end
    body.extend([0, 0]);
    body.extend(second_at.to_be_bytes());
    body.extend([0x01, 0x03, 0x12, 0x34, 0xFF]);
    // the stop's date, itself as the next sequence, stop display, the end
    body.extend(stop.to_be_bytes());
    body.extend(second_at.to_be_bytes());
    body.extend([0x02, 0xFF]);

    let size = (body.len() + 4) as u16;
    [
        &size.to_be_bytes()[..],
        &(control as u16).to_be_bytes(),
        &body,
    ]
    .concat()
}

/// Stop delays set from BlockDuration or left within a millisecond, SPUs
/// over several packs and of under 4 bytes, an index header of its own,
/// a langidx, and the languages
fn vobsub_case() -> Case {
    let index = b"# VobSub index file, v7 (do not modify this line!)\n#\nsize: 720x480\npalette: 000000, ffffff\n\0\0";
    let language = |id, code: &str| Element::Data(id, code.as_bytes().to_vec());
    let entries = vec![
        entry(
            1,
            SUBTITLES,
            "S_VOBSUB",
            vec![codec_private(index), language(id::LANGUAGE, "ger")],
        ),
        entry(
            2,
            SUBTITLES,
            "S_VOBSUB",
            vec![
                codec_private(b"size: 720x480\nlangidx: 3\n"),
                language(id::LANGUAGE_BCP47, "pt-BR"),
            ],
        ),
        entry(3, SUBTITLES, "S_VOBSUB", Vec::new()),
    ];
    let first = cluster(
        0,
        vec![
            // the SPU says about 1001 ms, the block 2000 ms
            cue(1, 1000, &spu(88, 1000), 2000),
            // 2002.5 ms against 2002 ms
            cue(1, 4000, &spu(176, 2010), 2002),
            simple_block(1, 8000, &spu(100, 5000)),
            cue(1, 9000, &[0, 2], 100),
            cue(2, 1000, &spu(88, 2015), 500),
            cue(2, 2000, &spu(88, 2016), 500),
            cue(3, 1000, &spu(88, 2017), 500),
            cue(3, 2000, &spu(88, 2018), 500),
        ],
    );
    let late = cluster(61 * 60_000, vec![cue(1, 0, &spu(88, 10), 1500)]);

    Case {
        name: "vobsub",
        entries,
        clusters: vec![first, late],
        outputs: vec![
            (1, "vobsub.idx"),
            (2, "vobsub-pt.idx"),
            (3, "vobsub-none.idx"),
        ],
    }
}

/// Byte order marks at the start of SRT cues, of a WebVTT header, of its
/// cues and of their additions' lines. A cue of one mark only is empty
fn byte_order_mark_case() -> Case {
    let marks = |count: usize| "\u{feff}".repeat(count).into_bytes();
    let with_marks = |count, text: &[u8]| [marks(count), text.to_vec()].concat();
    let entries = vec![
        entry(1, SUBTITLES, "S_TEXT/UTF8", Vec::new()),
        entry(
            2,
            SUBTITLES,
            "S_TEXT/WEBVTT",
            vec![codec_private(&with_marks(3, b"WEBVTT\n"))],
        ),
    ];
    let addition = [
        with_marks(3, b"align:start\n"),
        with_marks(1, b"lbl\n"),
        with_marks(3, b"NOTE c"),
    ]
    .concat();
    let comment_only = [b"\n\n".to_vec(), with_marks(2, b"NOTE d")].concat();
    let blocks = vec![
        cue(1, 1000, &with_marks(2, b"two marks"), 500),
        cue(1, 2000, &marks(1), 500),
        cue(1, 3000, &[b"after".to_vec(), marks(1)].concat(), 500),
        cue_with_addition(2, 1000, &with_marks(4, b"cue"), 500, &addition),
        cue_with_addition(2, 2000, b"x", 500, &comment_only),
    ];

    Case {
        name: "bom",
        entries,
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, "bom.srt"), (2, "bom.vtt")],
    }
}

fn cases() -> Vec<Case> {
    vec![
        srt_case(),
        ssa_case(),
        webvtt_case(),
        pgs_case(),
        vobsub_case(),
        byte_order_mark_case(),
    ]
}

#[test]
fn each_subtitle_framing_matches_mkvextract() {
    assert_cases_match_goldens(&cases());
}

/// mkvextract leaves such a last cue out
#[test]
fn the_last_srt_cue_without_a_duration_ends_where_it_starts() {
    let case = Case {
        name: "last",
        entries: vec![entry(1, SUBTITLES, "S_TEXT/UTF8", Vec::new())],
        clusters: vec![cluster(
            0,
            vec![simple_block(1, 1000, b"a"), simple_block(1, 2000, b"b")],
        )],
        outputs: vec![(1, "last.srt")],
    };
    let dir = tempfile::tempdir().unwrap();
    extracted(&case, dir.path()).unwrap();

    let mut expected = vec![0xEF, 0xBB, 0xBF];
    let cues = "1\n00:00:01,000 --> 00:00:02,000\na\n\n2\n00:00:02,000 --> 00:00:02,000\nb\n\n";
    write_lines(&mut expected, cues.as_bytes()).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("last.srt")).unwrap(),
        expected
    );
}

/// Writes the goldens with the dev `tools/` mkvextract
#[test]
#[ignore = "records the goldens with mkvextract"]
fn record_the_subtitle_goldens_with_mkvextract() {
    record_goldens(&cases());
}
