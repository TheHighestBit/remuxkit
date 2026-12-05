//! The merge's wait for an encode whose packets are not back yet: what
//! goes out ahead of it, when it is no longer waited for, and the clusters
//! and cue points that the first video track decides while its entry has
//! not come

use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::{Header, children, uint_child};
use muxkit::{Head, MatroskaFile, Muxer, MuxerOptions, PacketBuf, id};

use super::encoded_tests::{
    ENCODED_UID, KEPT_UID, encoding, entry_of, file_order, job, own_encode, packets,
    picture_and_sound, picture_run, run, sound_run, track, ultrafast,
};
use super::tests;
use super::{Mux, Source, mux};
use crate::dovi::{Carry, StreamFormat, plain_carry};
use crate::spec::{AudioCodec, Hdr10Plus, Preset, VideoEncode, X265Preset};
use crate::testing::{self, Element, cluster, ffmpeg_to_file, matroska, simple_block};

/// The top-level elements of the Segment of the finished Matroska file
/// `bytes`
fn segment_children(bytes: &[u8]) -> Vec<muxkit::ebml::Child<'_>> {
    let ebml = Header::parse(bytes).unwrap();
    let at = ebml.len() + ebml.size.unwrap() as usize;
    let segment = Header::parse(&bytes[at..]).unwrap();
    assert_eq!(segment.id, id::SEGMENT);
    let start = at + segment.len();

    children(&bytes[start..start + segment.size.unwrap() as usize]).unwrap()
}

/// The track a block of a cluster names: the first byte of its data, as
/// the tests' tracks have numbers below 127. And whether a SimpleBlock is
/// a keyframe
fn block_head(block: &muxkit::ebml::Child<'_>) -> (u64, bool) {
    let data = match block.header.id {
        id::SIMPLE_BLOCK => block.data,
        _ => {
            let fields = children(block.data).unwrap();
            let inner = fields.iter().find(|field| field.header.id == id::BLOCK);
            inner.unwrap().data
        }
    };
    let keyframe = block.header.id == id::SIMPLE_BLOCK && data[3] & 0x80 != 0;

    (u64::from(data[0] & 0x7F), keyframe)
}

/// The track and the keyframe flag of the first block of each cluster of
/// `file`, and the track of each cue point
fn layout(file: &Path) -> (Vec<(u64, bool)>, Vec<u64>) {
    let bytes = fs::read(file).unwrap();
    let mut clusters = Vec::new();
    let mut cued = Vec::new();
    for child in segment_children(&bytes) {
        match child.header.id {
            id::CLUSTER => {
                let fields = children(child.data).unwrap();
                let first = fields
                    .iter()
                    .find(|field| matches!(field.header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP));
                clusters.push(block_head(first.unwrap()));
            }
            id::CUES => {
                for point in children(child.data).unwrap() {
                    let fields = children(point.data).unwrap();
                    let positions = fields
                        .iter()
                        .filter(|f| f.header.id == id::CUE_TRACK_POSITIONS);
                    for position in positions {
                        let of_track = uint_child(&children(position.data).unwrap(), id::CUE_TRACK);
                        cued.push(of_track.unwrap().unwrap());
                    }
                }
            }
            _ => {}
        }
    }

    (clusters, cued)
}

/// The first video track decides the clusters, whether its entry comes late
/// or not. Here a second of sound is written ahead of the first picture
/// fed, and long ahead of x265's entry. The sound gets no cue point all the
/// same, as no sound does beside video
#[test]
fn a_picture_encode_whose_entry_comes_after_the_sound_decides_the_cue_points() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 1, 3, 1);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, x265),
        ],
        vec![track(0, 2, "1", KEPT_UID), track(1, 1, "0", ENCODED_UID)],
    );
    run(&job).unwrap();

    let order = file_order(&job.output);
    assert_eq!(
        order.first().map(|(track, _)| *track),
        Some(1),
        "the sound comes first"
    );
    let (_, cued) = layout(&job.output);
    assert!(
        !cued.is_empty() && cued.iter().all(|track| *track == 2),
        "{cued:?}"
    );
}

/// Of two video tracks, the first decides the clusters. The second is
/// encoded, and its entry comes late. Each cluster starts at a keyframe of
/// the first
#[test]
fn of_two_pictures_the_first_decides_the_clusters_where_the_second_is_encoded() {
    let dir = tempfile::tempdir().unwrap();
    let picture = "testsrc=size=64x64:rate=25:duration=2";
    let args = [
        "-f", "lavfi", "-i", picture, "-f", "lavfi", "-i", picture, "-map", "0", "-map", "1",
        "-c:v", "mpeg4", "-q:v", "5", "-g", "12", "-f", "matroska",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mkv", &args);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 1, ultrafast());
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 2, &input, x265),
        ],
        vec![track(0, 1, "0", KEPT_UID), track(1, 1, "1", ENCODED_UID)],
    );
    run(&job).unwrap();

    let (clusters, _) = layout(&job.output);
    let keyframes = packets(&input, 1).iter().filter(|(_, key, _)| *key).count();
    assert_eq!(clusters, vec![(1, true); keyframes]);
}

/// Every track of a WebM output has a reader of its own, so a wait for an
/// encode holds no packet. The fed track has a gap of 12 s, beside a kept
/// track of its file that has none, and the mux holds little. The Opus
/// encode of the fed track comes out with every block in the order of its
/// time: the muxer refuses a WebM block that goes back
#[test]
fn a_webm_output_takes_an_encode_of_a_track_with_a_gap_of_12_s_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let tone = "sine=frequency=440:sample_rate=48000:duration=16";
    let kept = [
        "-f", "lavfi", "-i", tone, "-c:a", "libopus", "-f", "matroska",
    ];
    let kept = ffmpeg_to_file(dir.path(), "kept.mka", &kept);
    let fed = [
        "-f", "lavfi", "-i", tone, "-t", "4", "-c:a", "ac3", "-f", "matroska",
    ];
    let fed = ffmpeg_to_file(dir.path(), "fed.mka", &fed);
    // the kept track, then the fed one, whose packets from 2 s on move 12 s
    // later
    let mut head = Head::new(MuxerOptions::new("a test"));
    let mut merged = Vec::new();
    for (file, gap) in [(&kept, false), (&fed, true)] {
        let mut read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
        let number = head.add_track(read.tracks()[0].clone()).unwrap();
        while let Some((_, mut packet)) = read.next_packet().unwrap() {
            if gap && packet.time >= Duration::from_secs(2) {
                packet.time += Duration::from_secs(12);
            }
            let mut held = PacketBuf::default();
            held.hold(&packet);
            merged.push((packet.time, number, held));
        }
    }
    merged.sort_by_key(|(time, ..)| *time);
    let gapped = at("gapped.mka");
    let mut muxer = Muxer::start(File::create(&gapped).unwrap(), head).unwrap();
    for (_, number, held) in &merged {
        muxer.write(*number, &held.as_packet()).unwrap();
    }
    muxer.finish().unwrap();

    let probe = testing::probed(&gapped);
    let opus = sound_run(&probe, 1, AudioCodec::Opus);
    let own = at("own.mka");
    own_encode(&opus, &gapped, 1, &own);
    let job = Mux {
        output: at("out.webm"),
        webm: true,
        // 12 s of the kept Opus are more than this
        most_held_bytes: 64 << 10,
        ..job(
            dir.path(),
            vec![
                Source::Matroska(gapped.clone()),
                encoding(0, 2, &gapped, opus),
            ],
            vec![track(0, 1, "0", KEPT_UID), track(1, 1, "1", ENCODED_UID)],
        )
    };
    run(&job).unwrap();

    let times = |packets: Vec<(Duration, bool, Vec<u8>)>| -> Vec<Duration> {
        packets.into_iter().map(|(time, _, _)| time).collect()
    };
    let encoded = times(packets(&job.output, 2));
    assert_eq!(encoded, times(packets(&own, 1)));
    assert!(
        encoded
            .windows(2)
            .any(|pair| pair[1] - pair[0] > Duration::from_secs(11))
    );
    assert_eq!(
        times(packets(&job.output, 1)).len(),
        times(packets(&kept, 1)).len()
    );
}

/// A picture that ends 30 s before its file's sound is waited for to the
/// file's end. x265 holds its last frames until its feed ends, and they
/// come in the order of their times
#[test]
fn a_picture_that_ends_30_s_before_the_sound_is_waited_for_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 1, 31, 0);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, x265),
        ],
        vec![track(1, 1, "0", ENCODED_UID), track(0, 2, "1", KEPT_UID)],
    );
    run(&job).unwrap();

    let order = file_order(&job.output);
    let last_picture = order.iter().rposition(|(track, _)| *track == 1).unwrap();
    let sound_before = order[..last_picture]
        .iter()
        .filter(|(track, _)| *track == 2);
    let latest = sound_before.map(|(_, time)| *time).max().unwrap();
    assert!(
        latest < Duration::from_millis(1200),
        "sound up to {latest:?} came first"
    );
    assert_eq!(packets(&job.output, 1).len(), 25);
}

/// Once what waits behind an encode since its last fed packet passes a
/// quarter of the bound, the encode is no longer waited for. The sound goes
/// on, and x265's last frames come when its feed ends, behind sound of
/// later times. The output holds each of them
#[test]
fn an_encode_is_let_go_once_what_waits_behind_it_passes_a_quarter_of_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 1, 31, 0);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let job = Mux {
        // 30 s of the sound are 720 kB, more than a quarter of this
        most_held_bytes: 1 << 20,
        ..job(
            dir.path(),
            vec![
                Source::Matroska(input.clone()),
                encoding(0, 1, &input, x265),
            ],
            vec![track(1, 1, "0", ENCODED_UID), track(0, 2, "1", KEPT_UID)],
        )
    };
    run(&job).unwrap();

    let order = file_order(&job.output);
    let last_picture = order.iter().rposition(|(track, _)| *track == 1).unwrap();
    let sound_before = order[..last_picture]
        .iter()
        .filter(|(track, _)| *track == 2);
    let latest = sound_before.map(|(_, time)| *time).max().unwrap();
    assert!(
        latest > Duration::from_secs(10),
        "sound up to {latest:?} came first"
    );
    assert_eq!(packets(&job.output, 1).len(), 25);
    testing::assert_decodes(&testing::ffmpeg(), &job.output);
}

/// What waits behind an encode counts only the packets the read holds. The
/// sound of the file is fed to an encode of its own and not kept, so the
/// read holds none of it, and the picture's encode is waited for to the
/// file's end. A count of the fed sound would pass a quarter of this bound
/// well before then, and leave x265's last frames behind sound of later
/// times
#[test]
fn a_packet_fed_to_another_encode_does_not_wait_behind_an_encode() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 1, 31, 0);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let flac = sound_run(&probe, 1, AudioCodec::Flac);
    let job = Mux {
        // 30 s of the sound are 720 kB, more than a quarter of this
        most_held_bytes: 1 << 20,
        ..job(
            dir.path(),
            vec![
                Source::Matroska(input.clone()),
                encoding(0, 1, &input, x265),
                encoding(0, 2, &input, flac),
            ],
            vec![track(1, 1, "0", ENCODED_UID), track(2, 1, "1", KEPT_UID)],
        )
    };
    run(&job).unwrap();

    let order = file_order(&job.output);
    let last_picture = order.iter().rposition(|(track, _)| *track == 1).unwrap();
    let sound_before = order[..last_picture]
        .iter()
        .filter(|(track, _)| *track == 2);
    let latest = sound_before.map(|(_, time)| *time).max().unwrap();
    assert!(
        latest < Duration::from_millis(1200),
        "sound up to {latest:?} came first"
    );
    assert_eq!(packets(&job.output, 1).len(), 25);
}

/// More of the source than the bound waits behind x265, which takes 20
/// frames before it gives one back. Each 40 ms of the sound is less than
/// a quarter of the bound, so the encode is waited for, and the mux fails
/// by the encode's name
#[test]
fn a_mux_fails_where_more_than_its_bound_waits_for_an_encode() {
    let dir = tempfile::tempdir().unwrap();
    let picture = "testsrc=size=64x64:rate=25:duration=2";
    let sound = "sine=frequency=440:sample_rate=48000:duration=2";
    let args = [
        "-f",
        "lavfi",
        "-i",
        picture,
        "-f",
        "lavfi",
        "-i",
        sound,
        "-map",
        "0",
        "-map",
        "1",
        "-c:v",
        "mpeg4",
        "-c:a",
        "pcm_s16le",
        "-ac",
        "2",
        "-f",
        "matroska",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mkv", &args);
    let probe = testing::probed(&input);
    let medium = VideoEncode {
        preset: Some(Preset::X265(X265Preset::Medium)),
        ..ultrafast()
    };
    let x265 = picture_run(&probe, 0, medium);
    let job = Mux {
        most_held_bytes: 64 << 10,
        ..job(
            dir.path(),
            vec![
                Source::Matroska(input.clone()),
                encoding(0, 1, &input, x265),
            ],
            vec![track(1, 1, "0", ENCODED_UID), track(0, 2, "1", KEPT_UID)],
        )
    };

    let failed = run(&job).unwrap_err().to_string();
    assert_eq!(
        failed,
        "more than 0 MiB of the source wait for the encode of video #0"
    );
}

/// A packet that is only fed waits for nothing: ffmpeg has it. The read
/// ahead for x265 holds the sound alone, a few kilobytes, where the
/// pictures it reads past are 720p frames of tens of kilobytes each
#[test]
fn the_pictures_read_ahead_for_an_encode_are_not_held() {
    let dir = tempfile::tempdir().unwrap();
    let picture = "testsrc=size=1280x720:rate=25:duration=2";
    let sound = "sine=frequency=440:sample_rate=44100:duration=2";
    let args = [
        "-f", "lavfi", "-i", picture, "-f", "lavfi", "-i", sound, "-map", "0", "-map", "1", "-c:v",
        "mpeg4", "-q:v", "1", "-c:a", "ac3", "-b:a", "192k", "-f", "matroska",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mkv", &args);
    let probe = testing::probed(&input);
    let x265 = picture_run(&probe, 0, ultrafast());
    let job = Mux {
        most_held_bytes: 64 << 10,
        ..job(
            dir.path(),
            vec![
                Source::Matroska(input.clone()),
                encoding(0, 1, &input, x265),
            ],
            vec![track(1, 1, "0", ENCODED_UID), track(0, 2, "1", KEPT_UID)],
        )
    };
    run(&job).unwrap();

    assert_eq!(packets(&job.output, 1).len(), 50);
}

/// A job with an encode looks at each file ahead of its packets, and reads
/// it once. A block before 0 in its tenth second would otherwise end the
/// first read there, and a second read would encode the sound again from
/// its start. The progress then went back
#[test]
fn a_job_with_an_encode_reads_a_file_with_a_block_before_0_once() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=44100:duration=20";
    let args = [
        "-f", "lavfi", "-i", tone, "-c:a", "ac3", "-b:a", "192k", "-f", "matroska",
    ];
    let tone = ffmpeg_to_file(dir.path(), "tone.mka", &args);
    let mut read = MatroskaFile::open(File::open(&tone).unwrap()).unwrap();
    let sound = Element::Data(id::TRACK_ENTRY, read.tracks()[0].data().to_vec());
    let text = tests::entry(2, 102, 17, "S_TEXT/UTF8", Vec::new());
    let mut seconds: Vec<Vec<Element>> = vec![Vec::new(); 21];
    while let Some((_, packet)) = read.next_packet().unwrap() {
        let millis = packet.time.as_millis() as u64;
        let frame = packet.frames.only().unwrap();
        let at = (millis % 1000) as i16;
        seconds[(millis / 1000) as usize].push(simple_block(1, at, frame));
    }
    // a line 100 ms before 0, in the cluster of the tenth second
    seconds[10].push(simple_block(2, -10_100, b"early"));
    let clusters = (seconds.into_iter().enumerate())
        .map(|(second, blocks)| cluster(second as u64 * 1000, blocks));
    let segment = [
        tests::info(None),
        Element::Master(id::TRACKS, vec![sound, text]),
    ];
    let source = matroska(segment.into_iter().chain(clusters).collect());
    let input = dir.path().join("in.mkv");
    fs::write(&input, source).unwrap();

    let probe = testing::probed(&tone);
    let flac = sound_run(&probe, 0, AudioCodec::Flac);
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 1, &input, flac),
        ],
        vec![track(1, 1, "0", ENCODED_UID), track(0, 2, "1", KEPT_UID)],
    );
    let mut told = Vec::new();
    let never = AtomicBool::new(false);
    mux(
        &job,
        &testing::ffmpeg(),
        &mut |share| told.push(share),
        &never,
    )
    .unwrap();

    let back = told.windows(2).find(|pair| pair[1] < pair[0]);
    assert_eq!(back, None, "{told:?}");
    assert_eq!(told.last(), Some(&1.0));
}

/// How far the blocks of track `number` of `file` lie behind the blocks of
/// the other tracks in the file's order: the most by which a block of
/// another track written ahead of one of its blocks lies later
fn most_behind(file: &Path, number: u64) -> Duration {
    let mut latest_other = Duration::ZERO;
    let mut behind = Duration::ZERO;
    for (track, time) in file_order(file) {
        match track == number {
            true => behind = behind.max(latest_other.saturating_sub(time)),
            false => latest_other = latest_other.max(time),
        }
    }

    behind
}

/// A carry that takes the HDR10+ of a metadata file holds an encoded
/// frame until it knows the frame's metadata. The tracks beside the encode
/// wait from the earliest frame the carry holds. So the encoded picture
/// lies no further behind the sound in the file's order than without the
/// metadata file, and the sound no further behind the picture. The picture
/// is 16 s of noise in GOPs of 8 s. Its frames are large, so the feed runs
/// less than a GOP ahead of the encode
#[test]
fn a_carry_that_holds_frames_keeps_the_sound_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let source = [
        "-f",
        "lavfi",
        "-i",
        "nullsrc=size=128x96:rate=25:duration=16,noise=alls=40:allf=t,format=yuv420p",
        "-f",
        "lavfi",
        "-i",
        "sine=duration=16",
        "-c:v",
        "libx265",
        "-x265-params",
        "keyint=200:min-keyint=200:crf=4:log-level=error",
        "-c:a",
        "ac3",
        "-b:a",
        "96k",
        "-f",
        "matroska",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mkv", &source);
    let probe = testing::probed(&input);
    let frames: Vec<String> = (0..400).map(testing::hdr10plus_frame).collect();
    let json = at("in.json");
    fs::write(&json, testing::hdr10plus_json(&frames)).unwrap();
    let frame_duration = entry_of(&input, 1).default_duration();
    let from_the_file = Carry {
        source: input.clone(),
        encoded: None,
        output: None,
        output_format: StreamFormat::Matroska,
        timestamps: None,
        frame_duration: frame_duration.map(|lasts| lasts.as_nanos() as u64),
        hdr10plus: Some(Hdr10Plus::File(json.clone())),
        hdr10plus_in: Some(json),
        ..plain_carry(&dir)
    };

    let mut behind = Vec::new();
    for (name, carry) in [("plain", None), ("file", Some(from_the_file))] {
        let out = at(name);
        fs::create_dir(&out).unwrap();
        let mut fed = encoding(0, 1, &input, picture_run(&probe, 0, ultrafast()));
        if let Source::Encoded(encoding) = &mut fed {
            encoding.carry = carry;
        }
        let job = job(
            &out,
            vec![Source::Matroska(input.clone()), fed],
            vec![track(1, 1, "0", ENCODED_UID), track(0, 2, "1", KEPT_UID)],
        );
        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");
        behind.push([most_behind(&job.output, 1), most_behind(&job.output, 2)]);
    }

    let frame = Duration::from_millis(40);
    for track in 0..2 {
        assert!(behind[1][track] <= behind[0][track] + frame, "{behind:?}");
    }
}
