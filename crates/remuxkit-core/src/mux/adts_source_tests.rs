//! A bare ADTS file, written by the muxer: each frame without its header
//! as a block at 1024 samples a frame, and the entry mkvmerge writes of the
//! file. The CodecPrivate is the AudioSpecificConfig of ISO/IEC 14496-3,
//! 1.6.2.1, worked out by hand from the header's fields

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::{children, read_float, read_uint};
use muxkit::{EntryEdits, TrackEntry, id};

use super::adts_tests::{Fields, header, lc_48k_stereo};
use super::tests::{output, run};
use super::{Mux, MuxError, MuxedChapters, MuxedTrack, Source, mux};
use crate::spec::Edit;
use crate::testing::{self, ffmpeg_to_file};

/// The ADTS file of a tone of `seconds` at `rate` in `channels` that the
/// bundle's ffmpeg encodes
fn encoded(dir: &Path, rate: u32, channels: u32, seconds: u32) -> PathBuf {
    let tone = format!("sine=frequency=440:sample_rate={rate}:duration={seconds}");
    let channels = channels.to_string();
    let name = format!("tone-{rate}-{channels}.aac");

    ffmpeg_to_file(
        dir,
        &name,
        &[
            "-f", "lavfi", "-i", &tone, "-ac", &channels, "-c:a", "aac", "-b:a", "128k", "-f",
            "adts",
        ],
    )
}

/// The frames of an ADTS stream, each by the aac_frame_length of its header:
/// 13 bits from the 31st bit of the header on (ISO/IEC 13818-7, 6.2)
fn frames_of(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let length = usize::from(bytes[at + 3] & 0x03) << 11
            | usize::from(bytes[at + 4]) << 3
            | usize::from(bytes[at + 5]) >> 5;
        frames.push(bytes[at..at + length].to_vec());
        at += length;
    }

    frames
}

/// The mux of the ADTS file at `path` into `out.mkv` beside it
fn adts_job(path: PathBuf) -> Mux {
    let output = path.with_file_name("out.mkv");

    Mux {
        sources: vec![Source::Adts(path)],
        output,
        webm: false,
        tracks: vec![MuxedTrack {
            source: 0,
            number: 0,
            label: "0".to_owned(),
            uid: 500,
            named: None,
            entry: EntryEdits::default(),
            sync: None,
            alone: false,
            tap: None,
            conversion: None,
        }],
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// The job of `bytes`, written as `in.aac` in `dir`
fn job_of(dir: &Path, bytes: &[u8]) -> Mux {
    let path = dir.join("in.aac");
    std::fs::write(&path, bytes).unwrap();

    adts_job(path)
}

/// Each block of the output: its time, its bytes and its keyframe flag
fn blocks(job: &Mux) -> Vec<(Duration, Vec<u8>, bool)> {
    let mut file = output(job);
    let mut out = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let bytes = packet.frames.iter().collect::<Vec<_>>().concat();
        out.push((packet.time, bytes, packet.keyframe));
    }

    out
}

/// The output's one entry
fn entry(job: &Mux) -> TrackEntry {
    let file = output(job);
    let [entry] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };

    entry.clone()
}

/// The value of the float `field` of the entry's Audio master
fn audio_float(entry: &TrackEntry, field: id::Id) -> Option<f64> {
    let audio = children(entry.child(id::AUDIO).unwrap()).unwrap();
    let found = audio.iter().find(|child| child.header.id == field)?;

    Some(read_float(found.data).unwrap())
}

/// The output holds each frame of `frames` without its header of
/// `header_bytes`, frame `n` at `n` × 1024 samples of `rate` to the
/// nearest tick of the output, and each a keyframe
fn assert_frames_at_their_samples(job: &Mux, frames: &[Vec<u8>], header_bytes: usize, rate: u64) {
    let scale = output(job).info().timestamp_scale;
    let blocks = blocks(job);
    assert_eq!(blocks.len(), frames.len());
    for (n, ((time, bytes, keyframe), frame)) in blocks.iter().zip(frames).enumerate() {
        assert_eq!(bytes[..], frame[header_bytes..], "frame {n}");
        assert!(keyframe, "frame {n}");
        let exact = n as u128 * 1024 * 1_000_000_000 / u128::from(rate);
        let off = time.as_nanos().abs_diff(exact);
        assert!(
            2 * off <= u128::from(scale),
            "frame {n}: {time:?} for {exact} ns"
        );
    }
}

#[test]
fn a_bare_aac_file_goes_out_frame_by_frame_at_1024_samples_a_frame() {
    let dir = tempfile::tempdir().unwrap();
    // five seconds, more than one read of the file holds
    let path = encoded(dir.path(), 48000, 2, 5);
    let frames = frames_of(&std::fs::read(&path).unwrap());
    assert!(frames.len() > 200);
    let job = adts_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_frames_at_their_samples(&job, &frames, 7, 48000);
    let entry = entry(&job);
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"A_AAC"[..]));
    assert_eq!(entry.uid(), Some(500));
    // object type 2, AAC LC: 00010. Index 3, 48 kHz: 0011. Configuration
    // 2: 0010. Then frameLengthFlag, dependsOnCoreCoder and extensionFlag
    assert_eq!(entry.codec_private(), Some(&[0x11, 0x90][..]));
    // 1024 samples at 48 kHz, cut to a nanosecond
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(21_333_333))
    );
    assert_eq!(audio_float(&entry, id::SAMPLING_FREQUENCY), Some(48000.0));
    assert_eq!(audio_float(&entry, id::OUTPUT_SAMPLING_FREQUENCY), None);
    let audio = children(entry.child(id::AUDIO).unwrap()).unwrap();
    let channels = audio.iter().find(|child| child.header.id == id::CHANNELS);
    assert_eq!(
        channels.map(|field| read_uint(field.data).unwrap()),
        Some(2)
    );
    // the output's Duration ends with the last frame
    let ends = frames.len() as f64 * 1024.0 / 48000.0;
    let lasts = output(&job).info().duration.unwrap().as_secs_f64();
    assert!((lasts - ends).abs() < 0.001, "{lasts} s");
}

/// mkvmerge leaves out a SamplingFrequency of 8000 Hz and a Channels of 1,
/// the values a reader takes where the entry states none (RFC 9559,
/// 5.1.4.1.29.1 and 5.1.4.1.29.3) [measured]
#[test]
fn the_codec_private_and_the_audio_master_follow_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let job_of_tone = |rate, channels| {
        let job = adts_job(encoded(dir.path(), rate, channels, 1));
        run(&job).unwrap();
        entry(&job)
    };
    let channels = |entry: &TrackEntry| {
        let audio = children(entry.child(id::AUDIO).unwrap()).unwrap();
        let field = audio.iter().find(|child| child.header.id == id::CHANNELS);
        field.map(|field| read_uint(field.data).unwrap())
    };

    // 00010, index 4 of 44.1 kHz: 0100, configuration 1: 0001, then 000
    let mono = job_of_tone(44100, 1);
    assert_eq!(mono.codec_private(), Some(&[0x12, 0x08][..]));
    assert_eq!(channels(&mono), None);
    assert_eq!(audio_float(&mono, id::SAMPLING_FREQUENCY), Some(44100.0));
    assert_eq!(
        mono.default_duration(),
        Some(Duration::from_nanos(23_219_954))
    );

    // configuration 6 is 5.1 (ISO/IEC 14496-3, table 1.19)
    let surround = job_of_tone(48000, 6);
    assert_eq!(surround.codec_private(), Some(&[0x11, 0xB0][..]));
    assert_eq!(channels(&surround), Some(6));

    // 8 kHz is the SamplingFrequency's default. 00010 1011 0001 000, then
    // 0x2B7, 00101, 1 and 1000 of 16 kHz
    let low = job_of_tone(8000, 1);
    assert_eq!(
        low.codec_private(),
        Some(&[0x15, 0x88, 0x56, 0xE5, 0xC0][..])
    );
    assert_eq!(audio_float(&low, id::SAMPLING_FREQUENCY), None);
    assert_eq!(
        audio_float(&low, id::OUTPUT_SAMPLING_FREQUENCY),
        Some(16000.0)
    );
}

/// The audio object type is profile_ObjectType plus 1 (ISO/IEC 14496-3,
/// 1.6.2.1): 1 for AAC Main. mkvmerge writes 0x09 0x90 of such a stream at
/// 48 kHz in stereo [measured]
#[test]
fn the_audio_object_type_is_the_headers_profile_plus_1() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    let main: Vec<Vec<u8>> = (frames.iter())
        .map(|frame| rewritten(|f| f.profile = 0, &frame[7..]))
        .collect();
    let job = job_of(dir.path(), &main.concat());

    run(&job).unwrap();

    // 00001 0011 0010 000
    assert_eq!(entry(&job).codec_private(), Some(&[0x09, 0x90][..]));
}

/// mkvmerge takes an ADTS stream of 24 kHz or less for HE-AAC with implicit
/// signalling, whose SBR doubles the rate [measured, on streams that hold
/// no SBR]. The config ends with the sync extension 0x2B7, the object type
/// 5 of SBR, sbrPresentFlag 1 and the index of the doubled rate (ISO/IEC
/// 14496-3, 1.6.2.1). The entry states the doubled rate as its output's
#[test]
fn a_stream_of_24_khz_or_less_is_taken_for_he_aac_as_mkvmerge_takes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = encoded(dir.path(), 24000, 2, 1);
    let frames = frames_of(&std::fs::read(&path).unwrap());
    let job = adts_job(path);

    run(&job).unwrap();

    // 00010 0110 0010 000, 01010110111 00101 1 0011 (48 kHz), and 000
    let entry = entry(&job);
    assert_eq!(
        entry.codec_private(),
        Some(&[0x13, 0x10, 0x56, 0xE5, 0x98][..])
    );
    assert_eq!(audio_float(&entry, id::SAMPLING_FREQUENCY), Some(24000.0));
    assert_eq!(
        audio_float(&entry, id::OUTPUT_SAMPLING_FREQUENCY),
        Some(48000.0)
    );
    // a frame lasts 1024 samples of the stream's own rate
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(42_666_666))
    );
    assert_frames_at_their_samples(&job, &frames, 7, 24000);
}

/// The config names the rate by the index the header gives it. mkvmerge
/// names 11025 Hz by the index of 12000 Hz, and 7350 Hz by that of 8000 Hz
/// [measured]: a choice of the standard over mkvmerge. A doubled rate with
/// no index of its own is written whole after the escape index 15
#[test]
fn a_rate_keeps_the_index_its_header_gives_it() {
    let dir = tempfile::tempdir().unwrap();
    let job_of_tone = |rate, channels| {
        let job = adts_job(encoded(dir.path(), rate, channels, 1));
        run(&job).unwrap();
        entry(&job)
    };

    // 00010 1010 0010 000, then 0x2B7, 00101, 1 and 0111 of 22050 Hz
    let entry = job_of_tone(11025, 2);
    assert_eq!(
        entry.codec_private(),
        Some(&[0x15, 0x10, 0x56, 0xE5, 0xB8][..])
    );
    assert_eq!(
        audio_float(&entry, id::OUTPUT_SAMPLING_FREQUENCY),
        Some(22050.0)
    );

    // 00010 1100 0001 000, then 0x2B7, 00101, 1, 1111 and 14700 in 24 bits
    let entry = job_of_tone(7350, 1);
    let config = [0x16, 0x08, 0x56, 0xE5, 0xF8, 0x01, 0xCB, 0x60];
    assert_eq!(entry.codec_private(), Some(&config[..]));
    assert_eq!(
        audio_float(&entry, id::OUTPUT_SAMPLING_FREQUENCY),
        Some(14700.0)
    );
}

/// A frame of `raw`, the raw data of a frame of AAC LC at 48 kHz in
/// stereo, under the header that `change` makes of the fields of that one.
/// A frame with a CRC holds the bytes 0x12 0x34 for it
fn rewritten(change: impl Fn(&mut Fields), raw: &[u8]) -> Vec<u8> {
    let mut fields = lc_48k_stereo(0);
    change(&mut fields);
    let crc = if fields.protection_absent {
        &[][..]
    } else {
        &[0x12, 0x34]
    };
    fields.frame_length = 7 + crc.len() + raw.len();

    [header(fields), crc.to_vec(), raw.to_vec()].concat()
}

/// The frames of a second of a stereo tone at 48 kHz
fn stereo_frames(dir: &Path) -> Vec<Vec<u8>> {
    frames_of(&std::fs::read(encoded(dir, 48000, 2, 1)).unwrap())
}

/// With protection_absent 0, a CRC of two bytes follows the header of a
/// frame of one raw data block (ISO/IEC 13818-7, 6.2). The block is the
/// frame's data. mkvmerge does not check the CRC [measured], and nor does
/// the reader: these CRCs are not the frames'
#[test]
fn a_frame_with_a_crc_goes_out_without_its_header_and_its_crc() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    let protected: Vec<Vec<u8>> = (frames.iter())
        .map(|frame| rewritten(|f| f.protection_absent = false, &frame[7..]))
        .collect();
    let job = job_of(dir.path(), &protected.concat());

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_frames_at_their_samples(&job, &protected, 9, 48000);
}

/// A Matroska block of A_AAC holds one raw data block. mkvmerge writes a
/// frame of two as one block, timed as one frame, and keeps a protected
/// frame's positions and CRCs in it [measured]
#[test]
fn a_frame_of_several_raw_data_blocks_fails_the_job_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    let two = [&frames[0][7..], &frames[1][7..]].concat();
    let paired = rewritten(|f| f.number_of_raw_data_blocks_in_frame = 1, &two);
    let job = job_of(dir.path(), &[paired, frames[2].clone()].concat());

    match run(&job) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("2 raw data blocks"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// An ID3v2 tag (ID3v2.4.0, 3.1) larger than one read of the file, and an
/// ID3v1 tag, the last 128 bytes of a file
#[test]
fn an_id3_tag_ahead_of_the_frames_and_one_at_the_end_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    let body = vec![0xFF; 100_000];
    let size = body.len();
    let syncsafe = [21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7F) as u8);
    let id3v2 = [b"ID3", &[4, 0, 0][..], &syncsafe, &body].concat();
    let mut id3v1 = b"TAG".to_vec();
    id3v1.resize(128, b' ');
    let job = job_of(dir.path(), &[id3v2, frames.concat(), id3v1].concat());

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_frames_at_their_samples(&job, &frames, 7, 48000);
}

/// An ID3v2 header that claims `size` bytes after it (ID3v2.4.0, 3.1),
/// then `body` bytes of 0x5A
fn id3v2(size: usize, body: usize) -> Vec<u8> {
    let syncsafe = [21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7F) as u8);

    [&b"ID3"[..], &[4, 0, 0], &syncsafe, &vec![0x5A; body]].concat()
}

/// `frames` with `inserted` between frame `after` and the one after it
fn with_inserted(frames: &[Vec<u8>], after: usize, inserted: &[u8]) -> Vec<u8> {
    [
        &frames[..after].concat()[..],
        inserted,
        &frames[after..].concat(),
    ]
    .concat()
}

/// The letters `ID3` and seven bytes after them, after frame 10, claim more
/// than the file holds, or a size that ends inside a frame of the stream.
/// mkvmerge keeps every frame [measured]. The 10 bytes hold no frame. A
/// claim past one read of the file is held against the file
#[test]
fn a_false_id3_marker_midway_is_left_out_and_the_job_says_so() {
    let dir = tempfile::tempdir().unwrap();
    // five seconds, more than one read of the file holds
    let frames = frames_of(&std::fs::read(encoded(dir.path(), 48000, 2, 5)).unwrap());
    // the claim that ends a byte into frame `nth`
    let into_frame = |nth: usize| frames[10..nth].concat().len() + 1;
    let past_one_read = frames.len() - 5;
    assert!(frames[..past_one_read].concat().len() > 64 << 10);

    for claim in [0x0FFF_FFFF, into_frame(20), into_frame(past_one_read)] {
        let job = job_of(dir.path(), &with_inserted(&frames, 10, &id3v2(claim, 0)));

        let warnings = run(&job).unwrap();

        assert_eq!(
            warnings,
            ["10 bytes of the source hold no ADTS frame, and are left out"],
            "{claim}"
        );
        assert_frames_at_their_samples(&job, &frames, 7, 48000);
    }
}

/// A tag midway that a frame follows, one that a tag follows, and one
/// larger than one read of the file
#[test]
fn a_real_id3_tag_midway_is_left_out_whole() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    for tags in [
        id3v2(30, 30),
        [id3v2(30, 30), id3v2(5, 5)].concat(),
        id3v2(100_000, 100_000),
    ] {
        let job = job_of(dir.path(), &with_inserted(&frames, 10, &tags));

        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        assert_frames_at_their_samples(&job, &frames, 7, 48000);
    }
}

/// A tag that claims 1000 bytes of which the file holds 100 is no tag. Its
/// header and its bytes hold no frame
#[test]
fn a_tag_that_the_files_end_cuts_is_left_out_and_the_job_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    let job = job_of(dir.path(), &[frames.concat(), id3v2(1000, 100)].concat());

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["110 bytes of the source hold no ADTS frame, and are left out"]
    );
    assert_frames_at_their_samples(&job, &frames, 7, 48000);
}

#[test]
fn bytes_that_hold_no_frame_are_left_out_and_the_job_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    // a syncword that starts a header of 96 kHz and no channels, and bytes
    // that start none
    let junk = [&[0xFF, 0xF1, 0x00, 0x00, 0xFF, 0xF0, 0x00][..], &[0x5A; 93]].concat();
    let bytes = [frames[..10].concat(), junk, frames[10..].concat()].concat();
    let job = job_of(dir.path(), &bytes);

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["100 bytes of the source hold no ADTS frame, and are left out"]
    );
    assert_frames_at_their_samples(&job, &frames, 7, 48000);
}

/// mkvmerge leaves out a frame that the file's end cuts [measured]
#[test]
fn a_file_cut_inside_its_last_frame_ends_with_the_frame_before() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    let whole = frames.concat();
    let cut = &whole[..whole.len() - frames.last().unwrap().len() / 2];
    let job = job_of(dir.path(), cut);

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["the source ends inside a frame. Its track ends there"]
    );
    assert_frames_at_their_samples(&job, &frames[..frames.len() - 1], 7, 48000);
}

/// A track has one configuration: one CodecPrivate, one rate and one
/// count of channels. mkvmerge writes the frames of another configuration
/// under the first one's [measured]
#[test]
fn a_stream_whose_rate_or_channels_change_fails_the_job_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let stereo = stereo_frames(dir.path());
    for other in [
        frames_of(&std::fs::read(encoded(dir.path(), 44100, 2, 1)).unwrap()),
        frames_of(&std::fs::read(encoded(dir.path(), 48000, 1, 1)).unwrap()),
    ] {
        let job = job_of(dir.path(), &[stereo.concat(), other.concat()].concat());

        match run(&job) {
            Err(MuxError::Failed(reason)) => {
                let after = format!("after frame {}", stereo.len());
                assert!(reason.contains(&after), "{reason}");
                assert!(reason.contains("from 48000 Hz of 2 channels"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }
}

/// Channel configuration 0 leaves the channels to a program config element
/// in the raw data (ISO/IEC 14496-3, table 1.19). mkvmerge refuses such a
/// file: "the sampling frequency or the number of channels is 0" [measured]
#[test]
fn a_stream_whose_channels_a_program_config_element_names_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let frames = stereo_frames(dir.path());
    let unnamed: Vec<Vec<u8>> = (frames.iter())
        .map(|frame| rewritten(|f| f.channel_configuration = 0, &frame[7..]))
        .collect();
    let job = job_of(dir.path(), &unnamed.concat());

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("no channel configuration"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_file_without_a_frame_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let job = job_of(dir.path(), &[0x5A; 4000]);

    assert!(matches!(run(&job), Err(MuxError::Failed(_))));
}

#[test]
fn a_cancel_stops_the_read_of_an_adts_file() {
    let dir = tempfile::tempdir().unwrap();
    let job = adts_job(encoded(dir.path(), 48000, 2, 1));

    let cancelled = mux(
        &job,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(true),
    );

    assert!(
        matches!(cancelled, Err(MuxError::Cancelled)),
        "{cancelled:?}"
    );
}
