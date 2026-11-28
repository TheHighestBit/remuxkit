use std::fs;

use super::tests::{
    copied_with_an_encode_of, described_tracks, element, encoded, entry_fields, every_track,
    fields_of, info, info_at, kept, room, segment, splice_stream, uid,
};
use super::*;
use crate::matroska::TEST_CALLER;
use crate::matroska::check::check;
use crate::matroska::ebml::uint_child;
use crate::matroska::tracks::{BlockAdditionMapping, SplicedTrack};
use crate::testing::{
    self, Element, block, block_group, cluster, dev_tool, matroska, mpeg4_ac3_file, run_mkvmerge,
    run_tool, simple_block, track_entry,
};

/// The source number of the video track of `described_tracks`
const VIDEO: u64 = 1;

// IDs the copy never names: two fields of a Video master, and one of its
// Colour master
const FLAG_INTERLACED: Id = 0x9A;
const COLOUR: Id = 0x55B0;
const MATRIX_COEFFICIENTS: Id = 0x55B1;

/// The BlockAddIDType of a Dolby Vision configuration record
const DVVC: u64 = 0x6476_7643;

/// The edits that replace the video track with track 1 of its encode.
/// The output keeps tracks 2 and 3 after it
fn replacing_the_video() -> CopyEdits {
    replacing_the_video_with(Vec::new())
}

/// The edits that replace the video track with track 1 of its encode,
/// whose entry gets `mappings`. The output keeps tracks 2 and 3 after it
fn replacing_the_video_with(mappings: Vec<BlockAdditionMapping>) -> CopyEdits {
    let spliced = SplicedTrack {
        from: VIDEO,
        number: 1,
        uid: Some(uid(VIDEO)),
        derived: false,
        mappings,
        ..Default::default()
    };
    let mut edits = kept(&[2, 3], &[]);
    edits.tracks.insert(0, OutputTrack::Spliced(spliced));

    edits
}

/// An encoded stream at 1 ms a tick: one HEVC track, then a cluster with
/// a block at each of `times`, in that order. A block's frame is its time
/// as text, after an `e`
fn encoded_video(times: &[i16]) -> Vec<u8> {
    let blocks = times
        .iter()
        .map(|&time| simple_block(1, time, format!("e{time}").as_bytes()));

    encoded_video_with(Vec::new(), blocks.collect())
}

/// An encoded stream at 1 ms a tick: one HEVC track whose entry also has
/// `more_fields`, then a cluster of `blocks`
fn encoded_video_with(more_fields: Vec<Element>, blocks: Vec<Element>) -> Vec<u8> {
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let mut fields = vec![
        Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
        Element::uint(id::TRACK_TYPE, 1),
    ];
    fields.extend(more_fields);

    matroska(vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![track_entry(1, 999, fields)]),
        cluster(0, blocks),
    ])
}

/// A cluster at `timestamp` with a block of track 1, then one of track 2
fn video_and_audio_cluster(timestamp: u64) -> Element {
    cluster(
        timestamp,
        vec![simple_block(1, 0, b"v"), simple_block(2, 0, b"a")],
    )
}

/// Each cluster of `file` in file order, as its Timestamp and then its
/// blocks. A block is written as its track, its frame and its timecode:
/// `1:e40@40`
fn clusters_as_text(file: &[u8]) -> Vec<String> {
    let mut clusters = Vec::new();
    for element in children(segment(file)).unwrap() {
        if element.header.id != id::CLUSTER {
            continue;
        }

        let fields = children(element.data).unwrap();
        let timestamp = uint_child(&fields, id::TIMESTAMP).unwrap().unwrap();
        let mut text = format!("{timestamp} |");
        for field in fields {
            if matches!(field.header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP) {
                let data = block_data(&field).unwrap();
                let head = block_head(data).unwrap();
                let frame = String::from_utf8_lossy(&data[head.length..]);
                text.push_str(&format!(" {}:{frame}@{}", head.track, head.timecode));
            }
        }

        clusters.push(text);
    }

    clusters
}

/// The clusters of the copy of `input` with `stream` as the encode of its
/// video track, in the form `clusters_as_text` gives
fn clusters_with_the_encoded_video(input: &[u8], stream: &[u8]) -> Vec<String> {
    let copied = copied_with_an_encode_of(input, replacing_the_video(), VIDEO, stream);

    clusters_as_text(&copied.unwrap().bytes)
}

#[test]
fn a_block_shown_after_its_cluster_ends_stays_before_the_blocks_that_follow_it() {
    // the audio the output keeps, and the video the encode replaces
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        cluster(
            0,
            vec![
                simple_block(1, 0, b"v0"),
                simple_block(2, 0, b"a0"),
                simple_block(2, 80, b"a80"),
            ],
        ),
        cluster(
            160,
            vec![simple_block(1, 0, b"v160"), simple_block(2, 5, b"a165")],
        ),
    ]);
    // each P-frame comes before the three B-frames that are shown before
    // it. The stream ends with fewer than 16 blocks waiting
    let stream = encoded_video(&[0, 160, 40, 80, 120, 320, 200, 240, 280]);

    // the frame at 160 ms is placed at 40 ms, the earliest time among the
    // frames that follow it. No block has a negative timecode. The
    // track's blocks keep the order the encode returned them in. No
    // cluster is added
    let expected = [
        "0 | 2:a0@0 1:e0@0 1:e160@160 1:e40@40 2:a80@80 1:e80@80 1:e120@120",
        "160 | 2:a165@5 1:e320@160 1:e200@40 1:e240@80 1:e280@120",
    ];
    assert_eq!(clusters_with_the_encoded_video(&input, &stream), expected);
}

#[test]
fn a_cluster_waits_until_a_video_block_is_placed_at_or_past_its_end() {
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        video_and_audio_cluster(0),
        video_and_audio_cluster(1000),
        video_and_audio_cluster(2000),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    fs::write(&from, &input).unwrap();
    let mut copier = Copier::open(&from, &to, replacing_the_video(), &TEST_CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    let held = |copier: &mut Copier| {
        copier.flush().unwrap();
        copier.held.len()
    };
    // a frame every 40 ms, returned in the order they are shown
    let splice = |copier: &mut Copier, frame: u64| {
        let block = EncodedBlock {
            track: 1,
            ticks: 40 * frame,
            timestamp_scale: 1_000_000,
            exact_time: None,
            element: simple_block(1, 0, b"e").bytes(),
        };
        copier.splice(VIDEO, block).unwrap();
    };

    // frame 25 is the one at 1000 ms. A frame is placed once 16 frames
    // have followed it
    for frame in 0..=40 {
        splice(&mut copier, frame);
    }

    assert_eq!(held(&mut copier), 3, "frame 24 is the last one placed");
    splice(&mut copier, 41);
    assert_eq!(held(&mut copier), 2, "frame 25 is placed");

    // the end of the stream places the frames that still wait
    copier.note_encode_ended(VIDEO).unwrap();
    assert_eq!(held(&mut copier), 0);
}

#[test]
fn a_block_goes_into_the_latest_cluster_in_file_order_when_timestamps_go_back() {
    let audio = |timestamp, frame: &[u8]| cluster(timestamp, vec![simple_block(2, 0, frame)]);
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        cluster(0, vec![simple_block(1, 0, b"v"), simple_block(2, 0, b"a0")]),
        audio(1000, b"a1000"),
        audio(900, b"a900"),
        audio(2000, b"a2000"),
    ]);
    let stream = encoded_video(&[0, 400, 800, 950, 1200, 1600, 2000]);

    let expected = [
        "0 | 2:a0@0 1:e0@0 1:e400@400 1:e800@800",
        "1000 | 2:a1000@0",
        "900 | 2:a900@0 1:e950@50 1:e1200@300 1:e1600@700",
        "2000 | 2:a2000@0 1:e2000@0",
    ];
    assert_eq!(clusters_with_the_encoded_video(&input, &stream), expected);
}

#[test]
fn a_block_out_of_reach_of_its_cluster_gets_a_cluster_at_its_placement_time() {
    // at 0.1 ms a tick a block's 16 bits reach 3.2 s, and the clusters
    // are 5 s apart
    let input = matroska(vec![
        info_at(100_000),
        room(),
        described_tracks(),
        cluster(0, vec![simple_block(1, 0, b"v"), simple_block(2, 0, b"a0")]),
        cluster(50_000, vec![simple_block(2, 0, b"a5000")]),
    ]);
    // the frame at 4080 ms comes before the one at 4040 ms
    let stream = encoded_video(&[0, 2000, 4000, 4080, 4040]);

    let expected = [
        "0 | 2:a0@0 1:e0@0 1:e2000@20000",
        "40000 | 1:e4000@0 1:e4080@800 1:e4040@400",
        "50000 | 2:a5000@0",
    ];
    assert_eq!(clusters_with_the_encoded_video(&input, &stream), expected);
}

/// A file of two clusters whose video track's entry also has `fields`.
/// Track 2 is its audio
fn input_with_video_fields(fields: Vec<Element>) -> Vec<u8> {
    let mut video = vec![Element::uint(id::TRACK_TYPE, 1)];
    video.extend(fields);
    let tracks = vec![
        track_entry(1, uid(1), video),
        track_entry(2, uid(2), Vec::new()),
        track_entry(3, uid(3), Vec::new()),
    ];

    matroska(vec![
        info(),
        room(),
        Element::Master(id::TRACKS, tracks),
        video_and_audio_cluster(0),
        video_and_audio_cluster(1000),
    ])
}

/// The data of the Video master the spliced track's entry has in the
/// copy. The input's Video master has `input_fields`, and the encoded
/// stream's has `encoded_fields`
fn spliced_video_master(input_fields: Vec<Element>, encoded_fields: Vec<Element>) -> Vec<u8> {
    let input = input_with_video_fields(vec![Element::Master(id::VIDEO, input_fields)]);
    let encoded_entry = vec![Element::Master(id::VIDEO, encoded_fields)];
    let stream = encoded_video_with(encoded_entry, vec![simple_block(1, 0, b"e0")]);
    let copied = copied_with_an_encode_of(&input, replacing_the_video(), VIDEO, &stream);
    let output = copied.unwrap().bytes;

    let entry = entry_fields(&element(&output, id::TRACKS), 1);
    let video = entry.into_iter().find(|(id, _)| *id == id::VIDEO);

    video.expect("the entry has a Video master").1
}

fn colour(matrix: u64) -> Element {
    Element::Master(COLOUR, vec![Element::uint(MATRIX_COEFFICIENTS, matrix)])
}

#[test]
fn a_cropped_picture_gets_ffmpegs_size_and_shape_and_the_inputs_colour() {
    // 1440 by 1080 pixels shown as 1920 by 1080, then 140 rows cut off
    // the top and the bottom. ffmpeg writes the shape as an aspect ratio
    let input = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 1080),
        Element::uint(FLAG_INTERLACED, 2),
        colour(9),
    ];
    let aspect = [
        Element::uint(id::DISPLAY_WIDTH, 12),
        Element::uint(id::DISPLAY_HEIGHT, 5),
        Element::uint(id::DISPLAY_UNIT, 3),
    ];
    let encoded = [
        vec![
            Element::uint(id::PIXEL_WIDTH, 1440),
            Element::uint(id::PIXEL_HEIGHT, 800),
            colour(1),
        ],
        aspect.to_vec(),
    ]
    .concat();

    let expected = [
        vec![
            Element::uint(id::PIXEL_WIDTH, 1440),
            Element::uint(id::PIXEL_HEIGHT, 800),
        ],
        aspect.to_vec(),
        vec![Element::uint(FLAG_INTERLACED, 2), colour(9)],
    ]
    .concat();
    assert_eq!(
        spliced_video_master(input, encoded),
        Element::Master(id::VIDEO, expected).data()
    );
}

#[test]
fn a_container_crop_is_left_out_since_ffmpeg_took_it_off_the_picture() {
    let input = vec![
        Element::uint(id::PIXEL_WIDTH, 1920),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::PIXEL_CROP_TOP, 140),
        Element::uint(id::PIXEL_CROP_BOTTOM, 140),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 800),
    ];
    // ffmpeg writes no display size for square pixels
    let encoded = vec![
        Element::uint(id::PIXEL_WIDTH, 1920),
        Element::uint(id::PIXEL_HEIGHT, 800),
    ];

    assert_eq!(
        spliced_video_master(input, encoded.clone()),
        Element::Master(id::VIDEO, encoded).data()
    );
}

#[test]
fn a_picture_that_keeps_its_size_keeps_the_inputs_display_size() {
    // a PixelCrop of 0 crops nothing
    let input = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::PIXEL_CROP_TOP, 0),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 1080),
    ];
    let encoded = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::DISPLAY_WIDTH, 4),
        Element::uint(id::DISPLAY_HEIGHT, 3),
        Element::uint(id::DISPLAY_UNIT, 3),
    ];

    let expected = vec![
        Element::uint(id::PIXEL_WIDTH, 1440),
        Element::uint(id::PIXEL_HEIGHT, 1080),
        Element::uint(id::DISPLAY_WIDTH, 1920),
        Element::uint(id::DISPLAY_HEIGHT, 1080),
    ];
    assert_eq!(
        spliced_video_master(input, encoded),
        Element::Master(id::VIDEO, expected).data()
    );
}

#[test]
fn a_spliced_video_entry_gets_its_own_mappings_and_room_for_its_codec_private() {
    // the input's Dolby Vision record describes the input's stream, not
    // the encoded one
    let record = Element::Master(
        id::BLOCK_ADDITION_MAPPING,
        vec![
            Element::uint(id::BLOCK_ADD_ID_TYPE, DVVC),
            Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![7]),
        ],
    );
    let input = input_with_video_fields(vec![Element::Data(id::NAME, b"Film".to_vec()), record]);
    // x265 writes its settings into the CodecPrivate
    let codec_private = Element::Data(id::CODEC_PRIVATE, vec![0x5A; 3000]);
    let stream = encoded_video_with(vec![codec_private], vec![simple_block(1, 0, b"e0")]);
    let carried = BlockAdditionMapping {
        name: None,
        id_type: DVVC,
        extra_data: vec![8, 1],
    };

    let edits = replacing_the_video_with(vec![carried]);
    let copied = copied_with_an_encode_of(&input, edits, VIDEO, &stream);
    let output = copied.unwrap().bytes;
    let entry = entry_fields(&element(&output, id::TRACKS), 1);
    let ids: Vec<Id> = entry.iter().map(|(id, _)| *id).collect();
    let expected = [
        id::TRACK_NUMBER,
        id::TRACK_UID,
        id::NAME,
        id::CODEC_ID,
        id::TRACK_TYPE,
        id::CODEC_PRIVATE,
        id::BLOCK_ADDITION_MAPPING,
    ];
    assert_eq!(ids, expected);
    assert_eq!(entry[5].1.len(), 3000);
    let mapping = fields_of(&entry[6].1);
    assert_eq!(mapping[1], (id::BLOCK_ADD_ID_EXTRA_DATA, vec![8, 1]));
}

/// The time and the track of each cue point of `file`
fn cue_times(file: &[u8]) -> Vec<(u64, u64)> {
    let mut cues = Vec::new();
    for point in children(&element(file, id::CUES)).unwrap() {
        let fields = children(point.data).unwrap();
        let time = uint_child(&fields, id::CUE_TIME).unwrap().unwrap();
        for positions in fields {
            if positions.header.id == id::CUE_TRACK_POSITIONS {
                let fields = children(positions.data).unwrap();
                let track = uint_child(&fields, id::CUE_TRACK).unwrap().unwrap();
                cues.push((time, track));
            }
        }
    }

    cues
}

#[test]
fn each_keyframe_of_a_spliced_video_track_gets_a_cue_point() {
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        video_and_audio_cluster(0),
        video_and_audio_cluster(1000),
    ]);
    // keyframes at 0 and at 1040 ms, each with a frame that refers to it
    let frame = |time: i16, flags: u8| {
        let text = format!("e{time}");
        Element::Data(id::SIMPLE_BLOCK, block(1, time, flags, text.as_bytes()))
    };
    let (keyframe, other) = (0x80, 0);
    let video = encoded_video_with(
        Vec::new(),
        vec![
            frame(0, keyframe),
            frame(40, other),
            frame(1040, keyframe),
            frame(1080, other),
        ],
    );
    // the audio is encoded too. Every block of it is a keyframe
    let audio = encoded(vec![cluster(
        0,
        vec![simple_block(1, 0, b"x0"), simple_block(1, 1000, b"x1000")],
    )]);
    let spliced_audio = SplicedTrack {
        from: 2,
        number: 1,
        uid: Some(uid(2)),
        derived: false,
        mappings: Vec::new(),
        ..Default::default()
    };
    let mut edits = replacing_the_video();
    edits.tracks[1] = OutputTrack::Spliced(spliced_audio);

    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    fs::write(&from, &input).unwrap();
    let mut copier = Copier::open(&from, &to, edits, &TEST_CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    splice_stream(&mut copier, VIDEO, &video[..]).unwrap();
    splice_stream(&mut copier, 2, &audio[..]).unwrap();
    copier.finish().unwrap();

    // the video is what a player seeks by, so the audio gets no cue point
    let output = fs::read(&to).unwrap();
    assert_eq!(cue_times(&output), [(0, 1), (1040, 1)]);
    let checked = check(&to).expect("the copy passes the checker");
    assert_eq!(checked.cues, 2);
}

#[test]
fn an_hevc_stream_that_ffmpeg_made_is_spliced_into_a_file_that_mkvmerge_made() {
    let ffmpeg = testing::ffmpeg();
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let (input, stream, output) = (path("in.mkv"), path("encoded.mkv"), path("out.mkv"));

    // three seconds of MPEG-4 video and of AC-3. Then the HEVC ffmpeg
    // makes of the video, at the input's times: 75 frames with B-frames
    // and a keyframe every second
    mpeg4_ac3_file(&ffmpeg, &mkvmerge, dir.path(), 3, 3);
    let read = ["-v", "error", "-copyts", "-i", &input, "-map", "0:0"];
    let encoder = "log-level=error:bframes=3:keyint=25:min-keyint=25:scenecut=0";
    let write = [
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        encoder,
        "-map_metadata",
        "-1",
        "-f",
        "matroska",
        &stream,
    ];
    run_tool(&ffmpeg, &[&read[..], &write].concat());

    // the HEVC takes the place of the MPEG-4, which mkvmerge wrote as
    // track 1
    let mut edits = every_track(Path::new(&input), &[]);
    let video = edits.tracks[0].kept().expect("every track is kept");
    let replaced = SplicedTrack {
        from: VIDEO,
        number: 1,
        uid: Some(video.uid),
        derived: false,
        mappings: Vec::new(),
        ..Default::default()
    };
    edits.tracks[0] = OutputTrack::Spliced(replaced);
    let mut copier =
        Copier::open(Path::new(&input), Path::new(&output), edits, &TEST_CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    let encoded = BufReader::new(File::open(&stream).unwrap());
    splice_stream(&mut copier, VIDEO, encoded).unwrap();
    assert_eq!(copier.finish().unwrap(), Vec::<String>::new());

    // every position is true, with a cue point for each keyframe. mkvmerge
    // reads the file
    let checked = check(Path::new(&output)).expect("the copy passes the checker");
    assert_eq!(checked.cues, 3, "{checked:?}");
    run_mkvmerge(&mkvmerge, &["-J", &output]);

    // ffmpeg decodes the output to the frames of the stream, each at the
    // stream's time
    let decoded = |file: &str| {
        let frames = ["-map", "0:v:0", "-f", "framemd5", "-"];
        run_tool(
            &ffmpeg,
            &[&["-v", "error", "-i", file], &frames[..]].concat(),
        )
    };
    let (frames, errors) = decoded(&output);
    assert_eq!(errors, "", "the output decodes without an error");
    assert_eq!(frames, decoded(&stream).0);
    let hashed = frames.lines().filter(|line| !line.starts_with('#'));
    assert_eq!(hashed.count(), 75);
}

#[test]
fn the_frames_of_a_carried_track_go_out_with_its_feed() {
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        cluster(
            0,
            vec![
                simple_block(1, 0, b"v0"),
                simple_block(2, 0, b"a0"),
                simple_block(1, 80, b"v80"),
                simple_block(1, 40, b"v40"),
            ],
        ),
        cluster(1000, vec![simple_block(2, 0, b"a1000")]),
        cluster(2000, vec![simple_block(1, 7, b"v2007")]),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    fs::write(&from, &input).unwrap();
    let edits = CopyEdits {
        fed: vec![2],
        carried: vec![VIDEO],
        ..replacing_the_video()
    };
    let mut copier = Copier::open(&from, &to, edits, &TEST_CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    assert_eq!(copier.timestamp_scale(), 1_000_000);

    // each frame comes with its time, in the order the track has them.
    // The audio is fed too, and its frames stay in its feed
    let parts = copier.take_feed_parts();
    let handed = |from: u64| -> Vec<(u64, Vec<(u64, FrameBuf)>)> {
        let of_track = parts.iter().filter(|part| part.from == from);
        of_track
            .map(|part| (part.block_count, part.frames.clone()))
            .collect()
    };
    let frame = |time: u64, bytes: &[u8]| (time, bytes.to_vec());
    assert_eq!(
        handed(VIDEO),
        [
            (
                3,
                vec![frame(0, b"v0"), frame(80, b"v80"), frame(40, b"v40")]
            ),
            (1, vec![frame(2007, b"v2007")]),
        ]
    );
    assert_eq!(handed(2), [(1, Vec::new()), (1, Vec::new())]);
}

#[test]
fn a_carried_block_takes_a_new_frame_and_its_source_frames_time() {
    let input = matroska(vec![
        info_at(100_000),
        room(),
        described_tracks(),
        video_and_audio_cluster(0),
        video_and_audio_cluster(10_000),
    ]);
    // the encode returns the frames at whole milliseconds. Their source
    // frames are at 41.7 ms and at 83.4 ms
    let duration = vec![Element::uint(id::BLOCK_DURATION, 42)];
    let returned = [
        simple_block(1, 42, b"e42"),
        block_group(1, 83, b"e83", duration),
    ];
    let source_times = [417, 834];

    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    fs::write(&from, &input).unwrap();
    let mut copier = Copier::open(&from, &to, replacing_the_video(), &TEST_CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    let entry = track_entry(1, 999, vec![Element::uint(id::TRACK_TYPE, 1)]);
    copier.take_encoded_entry(VIDEO, 1, &entry.data()).unwrap();
    for (element, time) in returned.iter().zip(source_times) {
        let block = EncodedBlock {
            track: 1,
            ticks: 0,
            timestamp_scale: 1_000_000,
            exact_time: None,
            element: element.bytes(),
        };
        assert!(block.frame().unwrap().starts_with(b"e"));
        let carried = block.with_frame(b"carried", Some(time)).unwrap();
        copier.splice(VIDEO, carried).unwrap();
    }
    copier.finish().unwrap();

    let output = fs::read(&to).unwrap();
    let expected = ["0 | 2:a@0 1:carried@417 1:carried@834", "10000 | 2:a@0"];
    assert_eq!(clusters_as_text(&output), expected);
}
