//! A fed encode against what the bundle's ffmpeg prints and does. Each
//! test feeds an ffmpeg packet by packet, as the mux feeds one, and reads
//! what comes back

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufReader, Write as _};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use muxkit::{FlacTotals, MatroskaFile, MatroskaStream, PacketFeed};

use super::fed_encode::{EncodeFailure, EncodeRun, FedEncode, Returned};
use super::{
    DecodedStream, EncodeInput, EncodeOutput, EncodedTrack, encode_args, leading_frames_warning,
    rewrap_args,
};
use crate::probe::{AudioTrack, Track, TrackKind};
use crate::spec::{
    AudioCodec, AudioEncode, Preset, VideoCodec, VideoEncode, VideoEncoder, X265Preset,
};
use crate::testing::{self, run_mkvmerge, run_tool};
use crate::tools::ToolProgram;

/// The app the tests' feeds name
const APP: &str = "a test 1.0";

/// A mono AC-3 tone of `secs` seconds at 44.1 kHz, which the bundle's
/// ffmpeg writes into `dir` as Matroska
fn ac3_file(dir: &Path, secs: u32) -> PathBuf {
    let tone = format!("sine=frequency=440:duration={secs}");
    let args = ["-f", "lavfi", "-i", &tone, "-c:a", "ac3", "-b:a", "192k"];

    testing::ffmpeg_to_file(dir, "in.mka", &[&args[..], &["-f", "matroska"]].concat())
}

/// The track `ac3_file` writes, as a probe has it
fn ac3_track() -> AudioTrack {
    let Track::Audio(mut audio) = testing::audio(1) else {
        unreachable!()
    };
    audio.common.codec = "ac3".to_owned();
    audio.channels = Some(1);
    audio.channel_layout = Some("mono".to_owned());
    audio.sample_rate = Some(44_100);

    audio
}

/// The encode of the fed track `source` to `codec`
fn encoded(source: &AudioTrack, codec: AudioCodec) -> EncodedTrack<'_> {
    EncodedTrack::Audio {
        stream: 0,
        encode: AudioEncode {
            codec,
            bitrate_kbps: None,
            downmix: None,
        },
        source,
    }
}

/// The run of an ffmpeg fed audio track 1 that writes `outputs`
fn audio_run(outputs: &[EncodeOutput]) -> EncodeRun {
    EncodeRun {
        label: "audio #1".to_owned(),
        kind: TrackKind::Audio,
        args: encode_args(&EncodeInput::Feed, outputs),
        log_tracks: Vec::new(),
        rewrap: None,
        encoder: None,
        decoded: None,
    }
}

/// The feed of the first track of the Matroska file `file`: each of its
/// packets, written as `PacketFeed` writes them. Also the count of packets
fn feed_of(file: &Path) -> (Vec<u8>, u64) {
    let mut source = MatroskaFile::open(BufReader::new(File::open(file).unwrap())).unwrap();
    let entry = source.tracks()[0].clone();
    let mut feed = PacketFeed::new(Vec::new(), &entry, APP, NonZeroU64::MIN).unwrap();
    let mut count = 0;
    while let Some((_, packet)) = source.next_packet().unwrap() {
        feed.packet(&packet).unwrap();
        count += 1;
    }

    (feed.finish().unwrap(), count)
}

/// `run` started on the bundle's ffmpeg with `coder_args`, and fed `feed`
/// whole. Returns the encode and what its stream returned, once ffmpeg has
/// read its feed to the end
fn fed_whole(run: &EncodeRun, coder_args: &[&str], feed: &[u8]) -> (FedEncode, Vec<Returned>) {
    let coder_args: Vec<OsString> = coder_args.iter().map(OsString::from).collect();
    let left_hardware = Arc::new(AtomicBool::new(false));
    let (encode, mut stdin, returned) =
        FedEncode::spawn(&testing::ffmpeg(), &coder_args, run, None, &left_hardware).unwrap();
    stdin.write_all(feed).expect("ffmpeg reads its whole feed");
    drop(stdin);

    (encode, returned.iter().collect())
}

/// How `run`, fed `feed` on the bundle's ffmpeg with `coder_args`, fails.
/// A write that fails, and a stream that ends while the feed is open, mean
/// that ffmpeg stopped early. Otherwise the feed is closed and the encode
/// finished
fn fed_failure(run: &EncodeRun, coder_args: &[&str], feed: &[u8]) -> EncodeFailure {
    let coder_args: Vec<OsString> = coder_args.iter().map(OsString::from).collect();
    let left_hardware = Arc::new(AtomicBool::new(false));
    let (mut encode, mut stdin, returned) =
        FedEncode::spawn(&testing::ffmpeg(), &coder_args, run, None, &left_hardware).unwrap();
    if stdin.write_all(feed).is_err() {
        drop(stdin);
        return encode.stopped_early();
    }

    drop(stdin);
    let failed = returned.iter().find_map(|returned| match returned {
        Returned::Failed(error) => Some(error),
        _ => None,
    });
    if let Some(error) = failed {
        return encode.stream_failed().unwrap_or_else(|| panic!("{error}"));
    }

    encode.finish().expect_err("the encode fails")
}

/// The entries of a stream, then each packet's track, time and frames
type ReadStream = (Vec<muxkit::TrackEntry>, Vec<(u64, Duration, Vec<u8>)>);

/// What a stream returned. Panics at a failed read
fn stream_of(returned: &[Returned]) -> ReadStream {
    let [Returned::Entries(entries), packets @ ..] = returned else {
        panic!("the stream starts with its entries: {returned:?}");
    };
    let packets = packets.iter().map(|returned| match returned {
        Returned::Packet(track, packet) => {
            let packet = packet.as_packet();
            let frames: Vec<u8> = packet.frames.iter().flatten().copied().collect();
            (*track, packet.time, frames)
        }
        other => panic!("{other:?} after the entries"),
    });

    (entries.clone(), packets.collect())
}

/// The entries and the packets of the Matroska stream `bytes`, as
/// `stream_of` gives them
fn read_stream(bytes: &[u8]) -> ReadStream {
    let mut stream = MatroskaStream::open(bytes).unwrap();
    let entries = stream.tracks().to_vec();
    let mut packets = Vec::new();
    while let Some((track, packet)) = stream.next_packet().unwrap() {
        let frames: Vec<u8> = packet.frames.iter().flatten().copied().collect();
        packets.push((track, packet.time, frames));
    }

    (entries, packets)
}

/// The stream ffmpeg writes of `input`, a Matroska file it reads itself,
/// when it makes `outputs` of it. Its entries and its packets, as
/// `stream_of` gives them
fn own_encode(input: &Path, outputs: &[EncodeOutput]) -> ReadStream {
    let own = testing::ffmpeg()
        .blocking_command()
        .args(["-v", "error"])
        .args(encode_args(&EncodeInput::File(input), outputs))
        .output()
        .unwrap();
    assert!(own.status.success());

    read_stream(&own.stdout)
}

/// An encode fed packet by packet returns the stream ffmpeg writes when it
/// reads the feed from a file: the same entry, then the same packets at
/// the same times. The entries come ahead of every packet.
///
/// The feed's frames are the file's it was read from, and so are the
/// encoded frames. Their times may differ by one of the file's ticks of
/// 1 ms. ffmpeg takes the times of a feed of 1 ns ticks as exact, where
/// the file's ticks rounded them. It counts the times of a file of 1 ms
/// ticks on from its samples
#[test]
fn an_encode_fed_packet_by_packet_returns_what_ffmpeg_makes_of_the_feed() {
    let dir = tempfile::tempdir().unwrap();
    let file = ac3_file(dir.path(), 3);
    let (feed, _) = feed_of(&file);
    let fed_file = dir.path().join("feed.mka");
    fs::write(&fed_file, &feed).unwrap();
    let source = ac3_track();
    let stdout = || EncodeOutput::Stdout {
        tracks: vec![encoded(&source, AudioCodec::Flac)],
    };

    let (encode, returned) = fed_whole(&audio_run(&[stdout()]), &[], &feed);
    assert_eq!(encode.finish(), Ok(Vec::new()));
    let (entries, packets) = stream_of(&returned);
    let (own_entries, own_packets) = own_encode(&fed_file, &[stdout()]);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].codec_private(), own_entries[0].codec_private());
    assert!(packets.len() > 10, "{} packets", packets.len());
    assert_eq!(packets, own_packets);

    let (_, of_file) = own_encode(&file, &[stdout()]);
    assert_eq!(packets.len(), of_file.len());
    for ((track, time, frame), (of_file_track, of_file_time, of_file_frame)) in
        packets.iter().zip(&of_file)
    {
        assert_eq!(
            (track, frame),
            (of_file_track, of_file_frame),
            "at {time:?}"
        );
        let apart = time.abs_diff(*of_file_time);
        assert!(
            apart <= Duration::from_millis(1),
            "{time:?} and {of_file_time:?}"
        );
    }
}

/// An ffmpeg that only writes an extraction writes nothing to its stdout,
/// and its stream returns nothing. A sound encode returns the blocks its
/// encoder makes, however many it was fed, and leaves out no leading
/// frames
#[test]
fn an_encode_that_only_writes_a_file_returns_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (feed, _) = feed_of(&ac3_file(dir.path(), 3));
    let source = ac3_track();
    let extraction = dir.path().join("out.flac");
    let file = EncodeOutput::Extraction {
        path: &extraction,
        track: encoded(&source, AudioCodec::Flac),
    };

    let (encode, returned) = fed_whole(&audio_run(&[file]), &[], &feed);
    assert_eq!(encode.missing_blocks_warning(10, 9), None);
    assert_eq!(encode.finish(), Ok(Vec::new()));
    assert!(returned.is_empty(), "{returned:?}");
    testing::assert_decodes(&testing::ffmpeg(), &extraction);
}

/// An ffmpeg that cannot be started fails the encode with one line that
/// says so, and no exit code
#[test]
fn an_ffmpeg_that_cannot_be_started_fails_with_one_line() {
    let missing = ToolProgram::External("no-such-ffmpeg".into());
    let left_hardware = Arc::new(AtomicBool::new(false));
    let spawned = FedEncode::spawn(&missing, &[], &audio_run(&[]), None, &left_hardware);
    let Err(failure) = spawned else {
        panic!("an ffmpeg that is not there started");
    };
    assert_eq!(failure.code, None);
    let [line] = &failure.errors[..] else {
        panic!("{failure:?}");
    };
    assert!(line.starts_with("ffmpeg could not be started: "), "{line}");
}

/// An encoded stream that is not Matroska cannot be read. Where ffmpeg
/// exited with 0, its exit says nothing of why, and the stream's own error
/// is the failure
#[test]
fn a_stream_that_does_not_read_is_no_failure_of_an_ffmpeg_that_exited_with_0() {
    let dir = tempfile::tempdir().unwrap();
    let (feed, _) = feed_of(&ac3_file(dir.path(), 3));
    let source = ac3_track();
    let mut run = audio_run(&[EncodeOutput::Stdout {
        tracks: vec![encoded(&source, AudioCodec::Flac)],
    }]);
    let muxer = run.args.len() - 2;
    assert_eq!(run.args[muxer], "matroska");
    run.args[muxer] = "flac".into();

    let (mut encode, returned) = fed_whole(&run, &[], &feed);
    let [Returned::Failed(error)] = &returned[..] else {
        panic!("{returned:?}");
    };
    assert!(error.to_string().contains("not an EBML file"), "{error}");
    assert_eq!(encode.stream_failed(), None);
}

/// The totals of a FLAC encode's frames, put into the STREAMINFO the
/// encode wrote to its pipe, are those ffmpeg writes into a FLAC file it
/// can seek in: the shortest and the longest frame, and the samples. The
/// samples are those the file decodes to. The MD5 stays zero, which a
/// STREAMINFO reads as unknown
#[test]
fn the_flac_totals_of_a_piped_encode_are_those_of_the_file_ffmpeg_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let (feed, _) = feed_of(&ac3_file(dir.path(), 5));
    let source = ac3_track();
    let extraction = dir.path().join("out.flac");
    let outputs = [
        EncodeOutput::Stdout {
            tracks: vec![encoded(&source, AudioCodec::Flac)],
        },
        EncodeOutput::Extraction {
            path: &extraction,
            track: encoded(&source, AudioCodec::Flac),
        },
    ];

    let (encode, returned) = fed_whole(&audio_run(&outputs), &[], &feed);
    assert_eq!(encode.finish(), Ok(Vec::new()));
    let (entries, packets) = stream_of(&returned);
    let mut totals = FlacTotals::default();
    let mut lasting = Duration::ZERO;
    for (_, _, frame) in &packets {
        lasting += totals.add(frame).unwrap().unwrap();
    }
    let piped = entries[0].codec_private().unwrap();
    let finished = totals.finished_codec_private(piped).unwrap();

    // "fLaC" and the header of the metadata block come ahead of the
    // STREAMINFO, in the file and in the CodecPrivate
    let file = fs::read(&extraction).unwrap();
    let (written, ours) = (&file[8..42], &finished[8..42]);
    assert_eq!(ours[..18], written[..18], "{piped:02x?}");
    assert_eq!(ours[18..], [0; 16]);
    assert_ne!(
        piped[8..26],
        written[..18],
        "the pipe's STREAMINFO lacks them"
    );

    let raw = dir.path().join("out.raw");
    let raw_text = raw.to_string_lossy().into_owned();
    let flac_text = extraction.to_string_lossy().into_owned();
    run_tool(
        &testing::ffmpeg(),
        &["-v", "error", "-i", &flac_text, "-f", "s16le", &raw_text],
    );
    // a mono sample of 16 bits takes two bytes
    let samples = fs::metadata(&raw).unwrap().len() / 2;
    let total = u64::from_be_bytes([
        0,
        0,
        0,
        ours[13] & 0x0F,
        ours[14],
        ours[15],
        ours[16],
        ours[17],
    ]);
    assert_eq!(total, samples);
    // each frame's length is rounded to a nanosecond
    let exact = u128::from(samples) * 1_000_000_000 / 44_100;
    let off = lasting.as_nanos().abs_diff(exact);
    assert!(
        off <= packets.len() as u128,
        "{lasting:?} for {samples} samples"
    );
}

/// An ffmpeg that fails gives its exit code, a line that names the encode's
/// track, and its own error lines
#[test]
fn an_ffmpeg_that_fails_gives_its_exit_code_and_its_error_lines() {
    let dir = tempfile::tempdir().unwrap();
    let (feed, _) = feed_of(&ac3_file(dir.path(), 3));
    let source = ac3_track();
    // the feed has one stream, and the run maps a sixth
    let missing = encoded(&source, AudioCodec::Flac).reading_stream(5);
    let run = audio_run(&[EncodeOutput::Stdout {
        tracks: vec![missing],
    }]);

    let failure = fed_failure(&run, &[], &feed);
    assert!(failure.code.is_some_and(|code| code != 0), "{failure:?}");
    assert_eq!(failure.errors[0], "the encode of audio #1 failed");
    let named = (failure.errors.iter()).any(|line| line.contains("matches no streams"));
    assert!(named, "{failure:?}");
}

/// An ffmpeg that exits with 0 before it has read its feed fails, and says
/// that it exited early: its log has no error line that would
#[test]
fn an_ffmpeg_that_exits_before_its_feed_ends_fails() {
    let dir = tempfile::tempdir().unwrap();
    // far more audio than ffmpeg reads ahead and a pipe holds
    let (feed, _) = feed_of(&ac3_file(dir.path(), 120));
    let source = ac3_track();
    let mut run = audio_run(&[EncodeOutput::Stdout {
        tracks: vec![encoded(&source, AudioCodec::Flac)],
    }]);
    // an output that ends after half a second, which ends the run. Before
    // `-f matroska pipe:1`
    let before_muxer = run.args.len() - 3;
    let half_a_second = ["-t".into(), "0.5".into()];
    run.args.splice(before_muxer..before_muxer, half_a_second);

    let failure = fed_failure(&run, &[], &feed);
    let expected = EncodeFailure {
        code: Some(0),
        errors: vec![
            "the encode of audio #1 failed".to_owned(),
            "ffmpeg exited before its feed ended".to_owned(),
        ],
    };
    assert_eq!(failure, expected);
}

/// A rewrap that fails leaves the encode no pipe to write to. Its line
/// comes first after the one that names the track, then its own error
/// lines, then the encode's
#[test]
fn a_failed_rewrap_says_so_ahead_of_the_encodes_lines() {
    let dir = tempfile::tempdir().unwrap();
    let (feed, _) = feed_of(&ac3_file(dir.path(), 30));
    let source = ac3_track();
    let mut run = audio_run(&[EncodeOutput::Stdout {
        tracks: vec![encoded(&source, AudioCodec::Flac)],
    }]);
    let muxer = run.args.len() - 2;
    assert_eq!(run.args[muxer], "matroska");
    run.args[muxer] = "nut".into();
    let broken = ["-f", "nut", "-i", "pipe:0", "-f", "no_such_muxer", "pipe:1"];
    run.rewrap = Some(broken.map(OsString::from).to_vec());

    let failure = fed_failure(&run, &[], &feed);
    assert!(failure.code.is_some_and(|code| code != 0), "{failure:?}");
    let rewrap_failed = "the ffmpeg that turns the encode of audio #1 into Matroska failed";
    assert_eq!(
        failure.errors[..2],
        ["the encode of audio #1 failed", rewrap_failed],
        "{failure:?}"
    );
    let own = (failure.errors.iter()).position(|line| line.contains("no_such_muxer"));
    assert_eq!(own, Some(2), "{failure:?}");
}

/// The ffmpegs of an encode with a rewrap are both killed at a cancel, and
/// the encode ends at once, though its ffmpeg would run for a minute and
/// never reads its feed
#[test]
fn a_cancel_kills_the_encode_and_its_rewrap() {
    #[rustfmt::skip]
    let idle = ["-re", "-f", "lavfi", "-i", "anullsrc", "-t", "60", "-c:a", "pcm_s16le",
        "-f", "nut", "pipe:1"];
    let run = EncodeRun {
        args: idle.map(OsString::from).to_vec(),
        rewrap: Some(rewrap_args()),
        ..audio_run(&[])
    };
    let left_hardware = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let (encode, stdin, returned) =
        FedEncode::spawn(&testing::ffmpeg(), &[], &run, None, &left_hardware).unwrap();
    let children = encode.children();
    assert_eq!(children.len(), 2);

    for child in &children {
        child.lock().unwrap().kill().unwrap();
    }
    drop(stdin);
    let _ = returned.iter().count();
    let failure = encode.finish().expect_err("a killed encode fails");
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_secs(20),
        "the encode took {waited:?}"
    );
    assert_ne!(failure.code, Some(0));
    for child in &children {
        let exited = child.lock().unwrap().try_wait().unwrap();
        assert!(exited.is_some(), "an ffmpeg runs on");
    }
}

/// ffmpeg's own AV1 decoder decodes through a hardware API alone. Asked to
/// decode with no API, it says so and decodes nothing. The encode fails,
/// and the line that says why comes first among ffmpeg's
#[test]
fn a_hardware_decode_of_av1_that_stops_fails_with_its_line_first() {
    let dir = tempfile::tempdir().unwrap();
    let picture = "testsrc2=size=64x64:rate=25";
    let args = [
        "-f",
        "lavfi",
        "-i",
        picture,
        "-frames:v",
        "5",
        "-c:v",
        "libsvtav1",
    ];
    let file = testing::ffmpeg_to_file(dir.path(), "av1.mkv", &args);
    let (feed, _) = feed_of(&file);
    let Track::Video(source) = testing::video(0) else {
        unreachable!()
    };
    let encode = x265_encode();
    let hevc = EncodedTrack::Video {
        stream: 0,
        encode,
        source: &source,
        written_hdr10: None,
        first_frame_shift_nanos: 0,
    };
    let run = EncodeRun {
        label: "video #0".to_owned(),
        kind: TrackKind::Video,
        args: encode_args(
            &EncodeInput::Feed,
            &[EncodeOutput::Stdout { tracks: vec![hevc] }],
        ),
        log_tracks: Vec::new(),
        rewrap: None,
        encoder: Some(encode.codec_encoder()),
        decoded: Some(DecodedStream {
            index: 0,
            codec: VideoCodec::Av1,
        }),
    };

    // the decoder a hardware decode names for an AV1 stream
    let failure = fed_failure(&run, &["-c:0", "av1"], &feed);
    let stop = "[av1] Your platform doesn't support hardware accelerated AV1 decoding.";
    assert_eq!(
        failure.errors[..2],
        ["the encode of video #0 failed", stop],
        "{failure:?}"
    );
    assert_eq!(
        (failure.errors.iter()).filter(|line| *line == stop).count(),
        1,
        "{failure:?}"
    );
}

/// An x265 encode at its fastest
fn x265_encode() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        quality: 28,
        preset: Some(Preset::X265(X265Preset::UltraFast)),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    }
}

/// A stream cut at a CRA picture starts with leading pictures that no
/// decoder can show. The encode returns fewer frames than it was fed, and
/// warns of the ones it left out. An encode that returns every frame does
/// not warn
#[test]
fn a_video_encode_that_leaves_out_leading_frames_warns_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let cut = dir.path().join("cut.hevc");
    testing::open_gop_cut_at_cra(&testing::ffmpeg(), &cut);
    let file = dir.path().join("cut.mkv");
    let (to, from) = (file.to_string_lossy(), cut.to_string_lossy());
    let mkvmerge = testing::dev_tool("mkvmerge").expect("tools/ has mkvmerge");
    run_mkvmerge(&mkvmerge, &["--quiet", "-o", &to, &from]);
    let (feed, fed) = feed_of(&file);
    let Track::Video(source) = testing::video(0) else {
        unreachable!()
    };
    let encode = x265_encode();
    let hevc = EncodedTrack::Video {
        stream: 0,
        encode,
        source: &source,
        written_hdr10: None,
        first_frame_shift_nanos: 0,
    };
    let run = EncodeRun {
        label: "video #0".to_owned(),
        kind: TrackKind::Video,
        args: encode_args(
            &EncodeInput::Feed,
            &[EncodeOutput::Stdout { tracks: vec![hevc] }],
        ),
        log_tracks: Vec::new(),
        rewrap: None,
        encoder: Some(encode.codec_encoder()),
        decoded: Some(DecodedStream {
            index: 0,
            codec: VideoCodec::Hevc,
        }),
    };

    let (encode, returned) = fed_whole(&run, &[], &feed);
    let (_, packets) = stream_of(&returned);
    let returned = packets.len() as u64;
    let left_out = fed - returned;
    assert!(
        (1..=16).contains(&left_out),
        "{fed} fed, {returned} returned"
    );
    assert_eq!(
        encode.missing_blocks_warning(fed, returned),
        Some(leading_frames_warning("video #0", left_out))
    );
    assert_eq!(encode.missing_blocks_warning(fed, fed), None);
    // more than a decoder reorders are no leading frames, and an encode
    // that returned nothing has failed
    let reordered_at_most = returned + 16;
    assert!(
        encode
            .missing_blocks_warning(reordered_at_most, returned)
            .is_some()
    );
    assert_eq!(
        encode.missing_blocks_warning(reordered_at_most + 1, returned),
        None
    );
    assert_eq!(encode.missing_blocks_warning(left_out, 0), None);
    encode.finish().unwrap();
}

/// The bytes of a hex dump `-show_data` prints, such as `00000000: 6f6e
/// 6574  onet`, of `size` bytes. Each line shows up to 16 bytes after its
/// offset, then the bytes as text
fn dumped_bytes(dump: &str, size: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    for line in dump.lines().filter(|line| line.len() > 10) {
        let on_line = (size - bytes.len()).min(16);
        let digits: Vec<u8> = (line[10..].bytes())
            .filter(|byte| *byte != b' ')
            .take(2 * on_line)
            .collect();
        for pair in digits.chunks(2) {
            let pair = std::str::from_utf8(pair).unwrap();
            bytes.push(u8::from_str_radix(pair, 16).unwrap());
        }
    }

    bytes
}

/// What ffprobe reads of a packet: its time, its duration where it states
/// one, its flags, its bytes, and its side data as ffprobe prints it
type ProbedPacket = (i64, Option<i64>, String, Vec<u8>, Vec<serde_json::Value>);

/// What ffprobe reads of each packet of the Matroska file `file`
fn probed_packets(file: &Path) -> Vec<ProbedPacket> {
    let file = file.to_string_lossy().into_owned();
    let entries = "packet=pts,duration,flags,size,data:packet_side_data";
    let args = [
        "-v",
        "error",
        "-nofind_stream_info",
        "-show_entries",
        entries,
        "-show_data",
        "-of",
        "json",
        &file,
    ];
    let (json, _) = run_tool(&testing::ffprobe(), &args);
    let probed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let number = |value: &serde_json::Value| match value {
        serde_json::Value::String(text) => text.parse::<i64>().unwrap(),
        value => value.as_i64().unwrap(),
    };

    let packets = probed["packets"].as_array().unwrap().iter();
    packets
        .map(|packet| {
            let size = number(&packet["size"]) as usize;
            let data = dumped_bytes(packet["data"].as_str().unwrap(), size);
            assert_eq!(data.len(), size);
            let side_data = packet["side_data_list"].as_array().cloned();
            (
                number(&packet["pts"]),
                packet.get("duration").map(number),
                packet["flags"].as_str().unwrap().to_owned(),
                data,
                side_data.unwrap_or_default(),
            )
        })
        .collect()
}

/// ffmpeg reads a feed of packets packet for packet, in nanoseconds: each
/// packet's time, its BlockDuration, its frames, and its BlockMore of
/// BlockAddID 1 and its DiscardPadding as side data. A lace of two frames
/// is two packets that share its duration. A packet of a picture that is
/// no keyframe reads as none, in a SimpleBlock and in a BlockGroup
#[test]
fn ffprobe_reads_a_feed_of_packets_packet_for_packet() {
    use muxkit::testing::{Element, track_entry};
    use muxkit::{Additions, Frames, Packet, TrackEntry, id};

    let dir = tempfile::tempdir().unwrap();
    let millis = Duration::from_millis;
    let lasting = |time, frame, lasts| {
        let mut packet = Packet::new(time, frame);
        packet.keyframe = true;
        packet.duration = Some(lasts);
        packet.keep_duration = true;
        packet
    };

    // 16-bit stereo at 48 kHz: four bytes a sample
    let audio = vec![
        Element::Data(id::SAMPLING_FREQUENCY, 48_000.0f64.to_be_bytes().to_vec()),
        Element::uint(id::CHANNELS, 2),
        Element::uint(id::BIT_DEPTH, 16),
    ];
    let pcm = track_entry(
        2,
        102,
        vec![
            Element::uint(id::TRACK_TYPE, 2),
            Element::Data(id::CODEC_ID, b"A_PCM/INT/LIT".to_vec()),
            Element::uint(id::MAX_BLOCK_ADDITION_ID, 1),
            Element::Master(id::AUDIO, audio),
        ],
    );
    let lace = [0..8, 8..16];
    let samples: Vec<u8> = (1..=16).collect();
    let mut laced = lasting(millis(1), b"", millis(2));
    laced.frames = Frames::laced(&samples, &lace);
    let mut added = lasting(millis(3), b"addedfr!", millis(1));
    added.additions = Additions::one(1, b"extra");
    // 48 samples
    added.discard_padding = Some(1_000_000);
    let packets = [
        lasting(Duration::ZERO, b"first fr", millis(1)),
        laced,
        added,
    ];
    let file = dir.path().join("pcm.mka");
    let entry = TrackEntry::from_source(&pcm.data()).unwrap();
    let mut feed = PacketFeed::new(Vec::new(), &entry, APP, NonZeroU64::MIN).unwrap();
    for packet in &packets {
        feed.packet(packet).unwrap();
    }
    fs::write(&file, feed.finish().unwrap()).unwrap();

    let read = probed_packets(&file);
    let times: Vec<(i64, Option<i64>, &[u8])> = (read.iter())
        .map(|(time, lasts, _, data, _)| (*time, *lasts, &data[..]))
        .collect();
    let expected: [(i64, Option<i64>, &[u8]); 4] = [
        (0, Some(1_000_000), b"first fr"),
        (1_000_000, Some(1_000_000), &samples[..8]),
        (2_000_000, Some(1_000_000), &samples[8..]),
        (3_000_000, Some(1_000_000), b"addedfr!"),
    ];
    assert_eq!(times, expected);
    assert!(read[..3].iter().all(|(.., side_data)| side_data.is_empty()));
    let side_data = &read[3].4;
    let additional = (side_data.iter())
        .find(|data| data["side_data_type"] == "Matroska BlockAdditional")
        .unwrap();
    assert_eq!(additional["block_additional_id"], 1);
    let additional = additional["block_additional_data"].as_str().unwrap();
    assert_eq!(dumped_bytes(additional, 5), b"extra");
    let skipped = (side_data.iter())
        .find(|data| data["side_data_type"] == "Skip Samples")
        .unwrap();
    assert_eq!(
        (&skipped["skip_samples"], &skipped["discard_padding"]),
        (&0.into(), &48.into())
    );

    // a picture's frames in decode order: a B-frame after the frame it
    // shows ahead of
    let size = vec![
        Element::uint(id::PIXEL_WIDTH, 64),
        Element::uint(id::PIXEL_HEIGHT, 64),
    ];
    let hevc = track_entry(
        1,
        101,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Master(id::VIDEO, size),
        ],
    );
    let picture = |time, frame, keyframe| {
        let mut packet = Packet::new(time, frame);
        packet.keyframe = keyframe;
        packet
    };
    let references = [-40_000_000, 40_000_000];
    let mut between = picture(millis(40), b"between", false);
    between.references = &references;
    let mut later = picture(Duration::from_secs(10), b"ten seconds on", true);
    later.duration = Some(millis(40));
    let packets = [
        picture(Duration::ZERO, b"first", true),
        picture(millis(80), b"after", false),
        between,
        later,
    ];
    let file = dir.path().join("hevc.mkv");
    let entry = TrackEntry::from_source(&hevc.data()).unwrap();
    let mut feed = PacketFeed::new(Vec::new(), &entry, APP, NonZeroU64::MIN).unwrap();
    for packet in &packets {
        feed.packet(packet).unwrap();
    }
    fs::write(&file, feed.finish().unwrap()).unwrap();

    let read: Vec<(i64, String, Vec<u8>)> = (probed_packets(&file).into_iter())
        .map(|(time, _, flags, data, _)| (time, flags, data))
        .collect();
    let expected = [
        (0, "K__", &b"first"[..]),
        (80_000_000, "___", b"after"),
        (40_000_000, "___", b"between"),
        (10_000_000_000, "K__", b"ten seconds on"),
    ]
    .map(|(time, flags, data)| (time, flags.to_owned(), data.to_vec()));
    assert_eq!(read, expected);
}
