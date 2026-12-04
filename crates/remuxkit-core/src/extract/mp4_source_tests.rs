use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use mp4ameta::{Img, ImgFmt, Tag};
use muxkit::id;

use super::framings_tests::{avc_pps, avc_sps, idr_slice, p_slice};
use super::subtitle_framings_tests::spu;
use super::test_streams::{self as streams, Case};
use super::{
    AttachmentExtraction, ExtractError, SourceContainer, SourceExtraction, TrackExtraction,
    TrackFile, extract,
};
use crate::mp4::{MatroskaEntry, Movie};
use crate::testing::{
    self, Element, Mp4Edit, Mp4File, Mp4Sample, Mp4Track, block_group, cluster, enda, esds,
    ffmpeg_to_file, hevc_frame, mp4_box, sample_entry, sound_entry, timed_text_entry,
    timed_text_sample, visual_entry,
};

/// Where a WAV file's samples start, after its headers
const WAV_HEADER_BYTES: usize = 104;

/// Where a WAV file's format tag lies
const WAV_FORMAT_TAG_AT: usize = 80;

/// The extraction of the MP4 file `input`, its times moved by
/// `moved_nanos`: each track by its track_ID to its path, and each cover
/// by its place to its path. Messages name a track by its track_ID
fn extraction(
    input: &Path,
    moved_nanos: i64,
    tracks: &[(u64, PathBuf)],
    covers: &[(u64, PathBuf)],
) -> SourceExtraction {
    let tracks = tracks.iter().map(|(number, path)| TrackExtraction {
        number: *number,
        label: number.to_string(),
        path: path.clone(),
        file: TrackFile::OfCodec,
    });
    let attachments = covers.iter().map(|(place, path)| AttachmentExtraction {
        place: *place,
        path: path.clone(),
    });

    SourceExtraction {
        source: input.to_owned(),
        container: SourceContainer::Mp4 { moved_nanos },
        tracks: tracks.collect(),
        attachments: attachments.collect(),
    }
}

/// `extract` of `extraction`, which is not cancelled
fn extracted(extraction: &SourceExtraction) -> Result<Vec<String>, ExtractError> {
    extract(extraction, &mut |_| {}, &AtomicBool::new(false))
}

/// The cues of an SRT file: each start and end line and its text, with LF
/// line ends and without the byte order mark
fn cues(path: &Path) -> Vec<String> {
    let text = String::from_utf8(std::fs::read(path).unwrap()).unwrap();
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");

    (text.split("\n\n"))
        .filter(|cue| !cue.is_empty())
        .map(|cue| cue.split_once('\n').unwrap().1.to_owned())
        .collect()
}

/// A `tx3g` track keyed `track_id` of cues 500 ms apart: no text, then
/// `One` in italics, no text, then `Two`
fn timed_text_track(track_id: u32) -> Mp4Track {
    let samples = [
        (timed_text_sample("", &[]), 500),
        (timed_text_sample("One", &[(0, 3)]), 400),
        (timed_text_sample("", &[]), 100),
        (timed_text_sample("Two", &[]), 500),
    ];
    let samples = (samples.iter())
        .map(|(sample, duration)| Mp4Sample::new(sample, *duration))
        .collect();

    Mp4Track::new(track_id, b"sbtl", timed_text_entry(), 1000, samples)
}

/// A PCM track keyed `track_id` of `entry`, whose samples of `bytes` each
/// go two to a chunk
fn pcm_track(track_id: u32, entry: Vec<u8>, samples: &[&[u8]]) -> Mp4Track {
    let samples = samples
        .iter()
        .map(|bytes| Mp4Sample::new(bytes, 1))
        .collect();
    let mut track = Mp4Track::new(track_id, b"soun", entry, 1000, samples);
    track.constant_size = true;
    track.chunk_sizes = vec![2];

    track
}

#[test]
fn the_tracks_of_an_mp4_are_extracted_in_one_read() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    // stereo 16-bit, then mono 24-bit, then mono floats, all big-endian
    let twos = pcm_track(
        2,
        sound_entry(b"twos", 0, 2, 16, 1000, &[]),
        &[&[1, 2, 3, 4], &[5, 6, 7, 8], &[9, 10, 11, 12]],
    );
    let in24 = pcm_track(
        3,
        sound_entry(b"in24", 0, 1, 24, 1000, &[enda(false)]),
        &[&[1, 2, 3], &[4, 5, 6]],
    );
    let floats = pcm_track(
        4,
        sound_entry(b"fl32", 0, 1, 32, 1000, &[]),
        &[&[0x3F, 0x80, 0, 0], &[0xBF, 0x80, 0, 0]],
    );
    let file = Mp4File::new(vec![timed_text_track(1), twos, in24, floats]);
    std::fs::write(&input, file.bytes()).unwrap();
    let out = |name: &str| dir.path().join(name);
    let tracks = [
        (1, out("text.srt")),
        (2, out("twos.wav")),
        (3, out("in24.wav")),
        (4, out("floats.wav")),
        (1, out("again.srt")),
    ];

    let warnings = extracted(&extraction(&input, 0, &tracks, &[])).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    // the samples of no text make no cue, and italics stay
    let expected = [
        "00:00:00,500 --> 00:00:00,900\n<i>One</i>",
        "00:00:01,000 --> 00:00:01,500\nTwo",
    ];
    assert_eq!(cues(&out("text.srt")), expected);
    assert_eq!(cues(&out("again.srt")), expected, "two files of one track");

    // WAV holds integers little-endian, and Matroska floats so
    let wav = |name: &str| std::fs::read(out(name)).unwrap();
    let tag = |wav: &[u8]| u16::from_le_bytes([wav[WAV_FORMAT_TAG_AT], wav[WAV_FORMAT_TAG_AT + 1]]);
    let twos = wav("twos.wav");
    assert_eq!(
        twos[WAV_HEADER_BYTES..],
        [2, 1, 4, 3, 6, 5, 8, 7, 10, 9, 12, 11]
    );
    assert_eq!(tag(&twos), 1);
    assert_eq!(wav("in24.wav")[WAV_HEADER_BYTES..], [3, 2, 1, 6, 5, 4]);
    let floats = wav("floats.wav");
    assert_eq!(
        floats[WAV_HEADER_BYTES..],
        [0, 0, 0x80, 0x3F, 0, 0, 0x80, 0xBF]
    );
    assert_eq!(tag(&floats), 3);
}

/// A track's edit list and the move of its file, named, with the times
/// of the two cues the extraction writes
type TimedShape = (&'static str, Option<Vec<Mp4Edit>>, i64, [&'static str; 2]);

#[test]
fn an_extracted_track_is_timed_by_its_edit_list_and_the_move() {
    let dir = tempfile::tempdir().unwrap();
    // the movie's timescale is 1000, as the track's
    let shapes: [TimedShape; 5] = [
        (
            "no edit list",
            None,
            0,
            [
                "00:00:00,500 --> 00:00:00,900",
                "00:00:01,000 --> 00:00:01,500",
            ],
        ),
        (
            "an edit from the first sample",
            Some(vec![Mp4Edit::new(1500, 0)]),
            0,
            [
                "00:00:00,500 --> 00:00:00,900",
                "00:00:01,000 --> 00:00:01,500",
            ],
        ),
        // nothing is trimmed: the edit's start moves every time back
        (
            "a cut at the first cue",
            Some(vec![Mp4Edit::new(1000, 500)]),
            0,
            [
                "00:00:00,000 --> 00:00:00,400",
                "00:00:00,500 --> 00:00:01,000",
            ],
        ),
        (
            "an empty edit, then the media",
            Some(vec![Mp4Edit::new(250, -1), Mp4Edit::new(1500, 0)]),
            0,
            [
                "00:00:00,750 --> 00:00:01,150",
                "00:00:01,250 --> 00:00:01,750",
            ],
        ),
        // the move of a primed track of AAC beside it
        (
            "the move",
            None,
            21_333_333,
            [
                "00:00:00,521 --> 00:00:00,921",
                "00:00:01,021 --> 00:00:01,521",
            ],
        ),
    ];
    for (shape, edits, moved, expected) in shapes {
        let mut text = timed_text_track(1);
        text.edits = edits;
        let input = dir.path().join("in.mp4");
        std::fs::write(&input, Mp4File::new(vec![text]).bytes()).unwrap();
        let output = dir.path().join("out.srt");

        extracted(&extraction(&input, moved, &[(1, output.clone())], &[])).unwrap();
        let times: Vec<String> = (cues(&output).iter())
            .map(|cue| cue.lines().next().unwrap().to_owned())
            .collect();
        assert_eq!(times, expected, "{shape}");
    }
}

/// No extracted file holds a time before 0. A cue that the move ends at
/// or before 0 is left out, and one it starts before 0 starts at 0. A
/// video that the move starts before 0 starts at 0 in its IVF file, whose
/// first frame the rest decode from
#[test]
fn an_extracted_track_the_move_starts_before_0_holds_no_time_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    // three frames 40 ms apart from 1 s, the first a keyframe
    let frames = [(1, 60), (2, 20), (3, 20)].map(|(seed, bytes)| streams::frame(seed, bytes));
    let samples = (frames.iter().enumerate())
        .map(|(n, frame)| Mp4Sample {
            sync: n == 0,
            ..Mp4Sample::new(frame, 40)
        })
        .collect();
    let mut vp9 = Mp4Track::new(
        2,
        b"vide",
        visual_entry(b"vp09", 64, 48, &[]),
        1000,
        samples,
    );
    vp9.edits = Some(vec![Mp4Edit::new(1000, -1), Mp4Edit::new(120, 0)]);
    (vp9.width, vp9.height) = (64, 48);
    let file = Mp4File::new(vec![timed_text_track(1), vp9]);
    std::fs::write(&input, file.bytes()).unwrap();
    let (srt, ivf) = (dir.path().join("out.srt"), dir.path().join("out.ivf"));

    // the cues lie at 500 to 900 ms and 1000 to 1500 ms, the frames at
    // 1000, 1040 and 1080 ms. The move puts them 1200 ms earlier
    let tracks = [(1, srt.clone()), (2, ivf.clone())];
    extracted(&extraction(&input, -1_200_000_000, &tracks, &[])).unwrap();
    assert_eq!(cues(&srt), ["00:00:00,000 --> 00:00:00,300\nTwo"]);
    let (_, times) = crate::dovi::whole_ivf_frame_times(&ivf).unwrap();
    assert_eq!(times.len(), 3);
    assert_eq!(times[0], 0);
    assert!(times.is_sorted_by(|a, b| a < b), "{times:?}");
}

#[test]
fn a_track_the_reader_refuses_is_named_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    let unknown = Mp4Track::new(
        2,
        b"soun",
        sound_entry(b"abcd", 0, 2, 16, 1000, &[]),
        1000,
        vec![Mp4Sample::new(&[1, 2], 1)],
    );
    let mut cut = timed_text_track(3);
    cut.edits = Some(vec![Mp4Edit::new(500, 0), Mp4Edit::new(500, 1000)]);
    let file = Mp4File::new(vec![timed_text_track(1), unknown, cut]);
    std::fs::write(&input, file.bytes()).unwrap();
    let out = |name: &str| dir.path().join(name);

    // an unknown sample entry, two media edits, and a track the file has
    // not
    for number in [2, 3, 4] {
        let tracks = [(1, out("text.srt")), (number, out("refused.out"))];
        let refused = extracted(&extraction(&input, 0, &tracks, &[]));
        let named = |track: &str| track == number.to_string();
        assert!(
            matches!(&refused, Err(ExtractError::Track { track, .. }) if named(track)),
            "{refused:?}"
        );
        assert!(!out("text.srt").exists(), "every track is checked first");
    }
}

/// A QuickTime `text` track extracts to SRT, as a `tx3g` track does: a
/// cue a sample of text, at its time. A UTF-8 byte-order mark is left out
/// of its cue. A text of another encoding than UTF-8 or UTF-16 behind a
/// byte-order mark fails the extraction by the track's label. A text that
/// holds U+0000 fails it by the label too. UTF-16 without a byte-order mark
/// holds U+0000
#[test]
fn a_quicktime_text_track_extracts_to_srt_and_one_it_cannot_read_fails_by_its_label() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mov");
    let sample = |text: &[u8]| [&(text.len() as u16).to_be_bytes()[..], text].concat();
    let text_track = |texts: &[&[u8]]| {
        let samples = (texts.iter()).map(|text| Mp4Sample::new(&sample(text), 500));
        let entry = sample_entry(b"text", &[0; 51], &[]);
        Mp4Track::new(1, b"text", entry, 1000, samples.collect())
    };
    let srt = dir.path().join("text.srt");
    let tracks = [TrackExtraction {
        number: 1,
        label: "0:2".to_owned(),
        path: srt.clone(),
        file: TrackFile::OfCodec,
    }];
    let extraction = SourceExtraction {
        tracks: tracks.to_vec(),
        ..extraction(&input, 0, &[], &[])
    };

    let file = Mp4File::new(vec![text_track(&[b"One", b"", b"\xEF\xBB\xBFTwo"])]);
    std::fs::write(&input, file.bytes()).unwrap();
    assert_eq!(extracted(&extraction).unwrap(), Vec::<String>::new());
    let expected = [
        "00:00:00,000 --> 00:00:00,500\nOne",
        "00:00:01,000 --> 00:00:01,500\nTwo",
    ];
    assert_eq!(cues(&srt), expected);

    // "café" in Mac OS Roman, and "hi" in UTF-16 without a mark
    for unread in [&b"caf\x8E"[..], &[0, b'h', 0, b'i']] {
        let file = Mp4File::new(vec![text_track(&[b"One", unread])]);
        std::fs::write(&input, file.bytes()).unwrap();
        let failed = extracted(&extraction);
        let named = |track: &str| track == "0:2";
        assert!(
            matches!(&failed, Err(ExtractError::Track { track, .. }) if named(track)),
            "{unread:?}: {failed:?}"
        );
    }
}

#[test]
fn a_file_cut_short_ends_its_tracks_where_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    let mut file = Mp4File::new(vec![timed_text_track(1)]);
    file.moov_first = true;
    let mut bytes = file.bytes();
    // into the last cue
    bytes.truncate(bytes.len() - 2);
    std::fs::write(&input, bytes).unwrap();
    let output = dir.path().join("out.srt");

    let warnings = extracted(&extraction(&input, 0, &[(1, output.clone())], &[])).unwrap();
    assert_eq!(cues(&output), ["00:00:00,500 --> 00:00:00,900\n<i>One</i>"]);
    assert_eq!(warnings.len(), 1, "the file ends inside a sample");
}

#[test]
fn a_cancelled_extraction_writes_no_frame() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mp4");
    std::fs::write(&input, Mp4File::new(vec![timed_text_track(1)]).bytes()).unwrap();
    let output = dir.path().join("out.srt");

    let extraction = extraction(&input, 0, &[(1, output)], &[]);
    let cancelled = extract(&extraction, &mut |_| {}, &AtomicBool::new(true));
    assert!(matches!(cancelled, Err(ExtractError::Cancelled)));
}

#[test]
fn covers_are_written_as_their_images_hold_them() {
    let dir = tempfile::tempdir().unwrap();
    let sine = ["-f", "lavfi", "-i", "sine=duration=0.1", "-c:a", "aac"];
    let input = ffmpeg_to_file(dir.path(), "in.mp4", &sine);
    let (png, jpeg, second_jpeg) = (vec![1; 40], vec![2; 30], vec![3; 20]);
    let mut tag = Tag::read_from_path(&input).unwrap();
    tag.add_artwork(Img::new(ImgFmt::Png, png.clone()));
    tag.add_artwork(Img::new(ImgFmt::Jpeg, jpeg));
    tag.add_artwork(Img::new(ImgFmt::Jpeg, second_jpeg.clone()));
    tag.write_to_path(&input).unwrap();
    let out = |name: &str| dir.path().join(name);

    let covers = [(1, out("cover.png")), (3, out("cover.3.jpg"))];
    let audio = [(1, out("in.aac"))];
    let warnings = extracted(&extraction(&input, 0, &audio, &covers)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(std::fs::read(out("cover.png")).unwrap(), png);
    assert_eq!(std::fs::read(out("cover.3.jpg")).unwrap(), second_jpeg);
    assert!(std::fs::metadata(out("in.aac")).unwrap().len() > 0);

    let missing = extracted(&extraction(&input, 0, &[], &[(4, out("cover.4.jpg"))]));
    assert!(
        matches!(missing, Err(ExtractError::Attachment { place: 4, .. })),
        "{missing:?}"
    );
    assert!(!out("cover.4.jpg").exists());

    // a cover that is missing is found before any file is made
    let covers = [(1, out("again.png")), (4, out("cover.4.jpg"))];
    let missing = extracted(&extraction(&input, 0, &audio, &covers));
    assert!(missing.is_err());
    assert!(!out("again.png").exists(), "every cover is checked first");
}

#[test]
fn the_covers_of_a_file_whose_tracks_the_reader_refuses_are_written() {
    let dir = tempfile::tempdir().unwrap();
    let sine = ["-f", "lavfi", "-i", "sine=duration=0.5", "-c:a", "aac"];
    let input = ffmpeg_to_file(dir.path(), "in.mp4", &sine);
    let mut tag = Tag::read_from_path(&input).unwrap();
    tag.add_artwork(Img::new(ImgFmt::Jpeg, vec![4; 24]));
    tag.write_to_path(&input).unwrap();
    // a track without its `stts`, under another name
    let mut file = std::fs::read(&input).unwrap();
    let stts = file.windows(4).position(|kind| kind == b"stts").unwrap();
    file[stts..stts + 4].copy_from_slice(b"none");
    std::fs::write(&input, file).unwrap();
    assert!(
        crate::mp4::Movie::read(&mut std::fs::File::open(&input).unwrap()).is_err(),
        "the reader does not read a track without an stts"
    );
    let output = dir.path().join("cover.jpg");

    extracted(&extraction(&input, 0, &[], &[(1, output.clone())])).unwrap();
    assert_eq!(std::fs::read(output).unwrap(), [4; 24]);
}

#[test]
fn an_mp4_cover_is_read_for_its_thumbnail() {
    let dir = tempfile::tempdir().unwrap();
    let sine = ["-f", "lavfi", "-i", "sine=duration=0.1", "-c:a", "aac"];
    let input = ffmpeg_to_file(dir.path(), "in.mp4", &sine);
    let mut tag = Tag::read_from_path(&input).unwrap();
    tag.add_artwork(Img::new(ImgFmt::Png, vec![5; 50]));
    tag.write_to_path(&input).unwrap();

    assert_eq!(crate::cover::mp4_cover(&input, 1, 50).unwrap(), [5; 50]);
    assert!(crate::cover::mp4_cover(&input, 1, 49).is_err(), "too large");
    assert!(crate::cover::mp4_cover(&input, 2, 50).is_err(), "no second");
    let not_mp4 = dir.path().join("in.mkv");
    std::fs::write(&not_mp4, testing::matroska_hevc(&[], &[])).unwrap();
    assert!(crate::cover::mp4_cover(&not_mp4, 1, 50).is_err());
}

/// One frame of a built track: its bytes and whether it is a keyframe.
/// The frames are 40 ms apart
type BuiltFrame = (Vec<u8>, bool);

/// Asserts that the track of `entry` in an MP4 of `frames` is extracted
/// to the files the extraction writes of a Matroska track of `frames`.
/// The Matroska entry takes the MP4 track's CodecPrivate, and `rest` of
/// its own. The extraction of the Matroska track is mkvextract's, by its
/// goldens. `handler` is the MP4 track's. The Matroska track is extracted
/// to `matroska_file`, and the MP4 track to a file of its extension
fn assert_extracted_as_from_matroska(
    handler: &[u8; 4],
    entry: Vec<u8>,
    codec_id: &str,
    rest: Vec<Element>,
    frames: &[BuiltFrame],
    matroska_file: &'static str,
) {
    let (_, ext) = matroska_file.split_once('.').unwrap();
    let dir = tempfile::tempdir().unwrap();
    let samples = (frames.iter())
        .map(|(bytes, keyframe)| Mp4Sample {
            sync: *keyframe,
            ..Mp4Sample::new(bytes, 40)
        })
        .collect();
    let mut track = Mp4Track::new(1, handler, entry, 1000, samples);
    (track.width, track.height) = (720, 576);
    let mp4 = dir.path().join("in.mp4");
    std::fs::write(&mp4, Mp4File::new(vec![track]).bytes()).unwrap();
    let mut file = std::io::Cursor::new(std::fs::read(&mp4).unwrap());
    let movie = Movie::read(&mut file).unwrap();
    let read = MatroskaEntry::read(&movie, &movie.tracks[0], &mut file).unwrap();

    let track_type = read.track_type();
    let mut fields = rest;
    fields.extend((read.codec_private).map(|private| Element::Data(id::CODEC_PRIVATE, private)));
    // each block lasts 40 ms, as each sample does. One that is no keyframe
    // names the block before it
    let blocks = (frames.iter().zip(0..))
        .map(|((bytes, keyframe), n)| {
            let mut fields = vec![Element::uint(id::BLOCK_DURATION, 40)];
            if !keyframe {
                fields.push(Element::Data(id::REFERENCE_BLOCK, vec![0xD8]));
            }
            block_group(1, n * 40, bytes, fields)
        })
        .collect();
    let case = Case {
        name: "matroska",
        entries: vec![streams::entry(1, track_type, codec_id, fields)],
        clusters: vec![cluster(0, blocks)],
        outputs: vec![(1, matroska_file)],
    };
    streams::extracted(&case, dir.path()).unwrap();

    let ours = dir.path().join(format!("mp4.{ext}"));
    extracted(&extraction(&mp4, 0, &[(1, ours.clone())], &[])).unwrap();
    let files = |stem: &str| match ext {
        "idx" => vec![format!("{stem}.idx"), format!("{stem}.sub")],
        _ => vec![format!("{stem}.{ext}")],
    };
    for (ours, theirs) in files("mp4").iter().zip(files("matroska")) {
        let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
        assert!(read(ours) == read(&theirs), "{codec_id}: {ours} differs");
    }
}

#[test]
fn avc_vp9_and_vobsub_in_mp4_are_extracted_as_from_matroska() {
    let (sps, pps) = (avc_sps(), avc_pps());
    let mut avcc = vec![1, 66, 0xC0, 30, 0xFF, 0xE1];
    avcc.extend((sps.len() as u16).to_be_bytes());
    avcc.extend(&sps);
    avcc.push(1);
    avcc.extend((pps.len() as u16).to_be_bytes());
    avcc.extend(&pps);
    let avc1 = visual_entry(b"avc1", 64, 64, &[mp4_box(b"avcC", &avcc)]);
    let units = |nals: &[&[u8]]| hevc_frame(nals);
    let frames = [
        (units(&[&idr_slice(0)]), true),
        (units(&[&p_slice(1)]), false),
        (units(&[&idr_slice(1)]), true),
    ];
    let video = streams::video(64, 64);
    assert_extracted_as_from_matroska(
        b"vide",
        avc1,
        "V_MPEG4/ISO/AVC",
        vec![video],
        &frames,
        "matroska.h264",
    );

    let vp09 = visual_entry(b"vp09", 640, 360, &[]);
    let frames = [
        (streams::frame(1, 60), true),
        (streams::frame(2, 20), false),
        (streams::frame(3, 20), false),
    ];
    let vp9 = vec![
        streams::video(640, 360),
        Element::uint(id::DEFAULT_DURATION, 40_000_000),
    ];
    assert_extracted_as_from_matroska(b"vide", vp09, "V_VP9", vp9, &frames, "matroska.ivf");

    // a palette of sixteen colours, each a byte of 0 and Y, Cr, Cb
    let palette: Vec<u8> = (0..16u8).flat_map(|n| [0, 16 + n * 10, 128, 128]).collect();
    let mp4s = sample_entry(b"mp4s", &[], &[esds(0xE0, Some(&palette))]);
    let frames = [(spu(88, 1000), true), (spu(176, 2010), true)];
    // the MP4 track's language is undetermined, and Matroska's default English
    let und = vec![Element::Data(id::LANGUAGE, b"und".to_vec())];
    assert_extracted_as_from_matroska(b"subp", mp4s, "S_VOBSUB", und, &frames, "matroska.idx");
}
