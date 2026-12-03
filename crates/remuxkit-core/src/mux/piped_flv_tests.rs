//! FLV files that ffmpeg reads, written by the muxer: held against the
//! fixtures' own tags, their times and the configurations they state

use std::time::Duration;

use muxkit::ebml::children;
use muxkit::id;

use super::piped_picture_tests::fixture_in;
use super::piped_tests::{packets, piped_job};
use super::tests::{output, run};

/// The TagType of an audio tag (the Adobe Flash Video file format
/// specification, version 10.1, E.4.1)
const AUDIO_TAG: u8 = 8;

/// The TagType of a video tag
const VIDEO_TAG: u8 = 9;

/// The FrameType of a keyframe (E.4.3.1)
const KEYFRAME: u8 = 1;

/// The AVCPacketType and the AACPacketType of a sequence header, which holds
/// the stream's configuration (E.4.3.1, E.4.2.1)
const SEQUENCE_HEADER: u8 = 0;

/// The AVCPacketType of a frame's NAL units and the AACPacketType of a
/// frame of AAC. An AVCPacketType of 2 ends the sequence, and holds no frame
const FRAME: u8 = 1;

/// A tag of an FLV file: its TagType, its time in milliseconds and its data
struct Tag {
    kind: u8,
    millis: i64,
    data: Vec<u8>,
}

fn u24(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
}

/// The tags of an FLV file (E.2, E.3). The header states where the first
/// tag's PreviousTagSize starts. A tag's Timestamp is 24 bits, and its
/// TimestampExtended the 8 above them
fn flv_tags(bytes: &[u8]) -> Vec<Tag> {
    let header = u32::from_be_bytes(bytes[5..9].try_into().unwrap());
    let mut at = header as usize + 4;
    let mut tags = Vec::new();
    while at + 11 <= bytes.len() {
        let size = u24(&bytes[at + 1..]) as usize;
        let millis = u24(&bytes[at + 4..]) | u32::from(bytes[at + 7]) << 24;
        tags.push(Tag {
            kind: bytes[at] & 0x1F,
            millis: i64::from(millis),
            data: bytes[at + 11..at + 11 + size].to_vec(),
        });
        at += 11 + size + 4;
    }

    tags
}

/// The CompositionTime of an AVC video tag: milliseconds from its time to
/// the time its frame is shown, a signed 24 bits
fn composition_time(data: &[u8]) -> i64 {
    let unsigned = i64::from(u24(&data[2..]));

    (unsigned << 40) >> 40
}

/// The fixture is an FLV of a second of H.264 with B frames and AAC. Its
/// sound starts at 57 ms and its first frame is shown at 80 ms, and the job
/// moves the file to start with the sound. Each frame goes out at the time
/// its tag states plus its CompositionTime, and each frame of sound at its
/// tag's time. A keyframe tag's frame is a keyframe. The entries hold the
/// configurations the sequence headers state
#[test]
fn the_frames_of_an_flv_go_out_at_their_tags_times() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_in(dir.path(), "h264-aac.flv");
    let tags = flv_tags(&std::fs::read(&path).unwrap());
    let of = |kind: u8| tags.iter().filter(move |tag| tag.kind == kind);
    let configured = |kind: u8| of(kind).find(|tag| tag.data[1] == SEQUENCE_HEADER);
    let framed = |kind: u8| of(kind).filter(|tag| tag.data[1] == FRAME);
    let shown = |tag: &Tag| tag.millis + composition_time(&tag.data);
    let first_shown = framed(VIDEO_TAG).map(shown).min().unwrap();
    let first_heard = framed(AUDIO_TAG).map(|tag| tag.millis).min().unwrap();
    let moved = first_shown.min(first_heard);
    let job = piped_job(path, -moved * 1_000_000, &[0, 1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let at = |millis: i64| Duration::from_millis((millis - moved) as u64);
    let frames = framed(VIDEO_TAG).map(|tag| (1, at(shown(tag)), tag.data[5..].to_vec()));
    let sound = framed(AUDIO_TAG).map(|tag| (2, at(tag.millis), tag.data[2..].to_vec()));
    let out = packets(&job);
    let of_track = |number: u64| -> Vec<(u64, Duration, Vec<u8>)> {
        let own = out.iter().filter(|(of, ..)| *of == number);
        own.cloned().collect()
    };
    assert!(
        of_track(1) == frames.collect::<Vec<_>>(),
        "the picture differs"
    );
    assert!(
        of_track(2) == sound.collect::<Vec<_>>(),
        "the sound differs"
    );

    let mut file = output(&job);
    let [picture, sound] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };
    let avc_config = &configured(VIDEO_TAG).unwrap().data[5..];
    assert_eq!(picture.codec_private(), Some(avc_config));
    let aac_config = &configured(AUDIO_TAG).unwrap().data[2..];
    assert_eq!(sound.codec_private(), Some(aac_config));
    let mut keyframes = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        if number == 1 {
            keyframes.push(packet.keyframe);
        }
    }
    let keyed = framed(VIDEO_TAG).map(|tag| tag.data[0] >> 4 == KEYFRAME);
    assert_eq!(keyframes, keyed.collect::<Vec<_>>());
}

/// The fixture is an FLV of Sorenson H.263 and MP3, whose tags hold the
/// frames after a byte of their own. Matroska has no CodecID of its own for
/// Sorenson H.263, so ffmpeg writes it as a Video for Windows track. Its
/// frames are shown in the order they are decoded in, at their tags'
/// times. The file states no shape of the pixels. The output then states
/// no display size, which a reader takes to be the picture's (RFC 9559,
/// 5.1.4.1.28.10)
#[test]
fn an_flvs_sorenson_picture_and_mp3_go_out_at_their_tags_times() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_in(dir.path(), "sorenson-mp3.flv");
    let tags = flv_tags(&std::fs::read(&path).unwrap());
    let job = piped_job(path, 0, &[0, 1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let of = |kind: u8| -> Vec<(Duration, Vec<u8>)> {
        let tags = tags.iter().filter(move |tag| tag.kind == kind);
        let at = |millis: i64| Duration::from_millis(millis as u64);
        tags.map(|tag| (at(tag.millis), tag.data[1..].to_vec()))
            .collect()
    };
    let out = packets(&job);
    let of_track = |number: u64| -> Vec<(Duration, Vec<u8>)> {
        let own = out.iter().filter(|(of, ..)| *of == number);
        own.map(|(_, time, bytes)| (*time, bytes.clone())).collect()
    };
    assert!(of_track(1) == of(AUDIO_TAG), "the sound differs");
    assert!(of_track(2) == of(VIDEO_TAG), "the picture differs");

    let file = output(&job);
    let picture = &file.tracks()[1];
    assert_eq!(picture.child(id::CODEC_ID), Some(&b"V_MS/VFW/FOURCC"[..]));
    let video = children(picture.child(id::VIDEO).unwrap()).unwrap();
    let fields: Vec<id::Id> = video.iter().map(|field| field.header.id).collect();
    assert!(!fields.contains(&id::DISPLAY_UNIT), "{fields:?}");
    assert!(!fields.contains(&id::DISPLAY_WIDTH), "{fields:?}");
    let sound = &file.tracks()[0];
    assert_eq!(sound.child(id::CODEC_ID), Some(&b"A_MPEG/L3"[..]));
}
