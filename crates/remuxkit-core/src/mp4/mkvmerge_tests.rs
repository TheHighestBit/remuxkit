use std::fs::{self, File};
use std::io::{BufReader, Cursor};
use std::path::Path;

use hevc_parser::hevc::{NAL_PPS, NAL_SPS, NAL_UNSPEC63, NAL_VPS};
use matroska_demuxer::{Frame, MatroskaFile};

use super::clock::{Move, TrackClock};
use super::entry::{MatroskaEntry, MediaFacts};
use super::ffmpeg_encode_times_tests::edit_shapes;
use super::file_order::{FileOrderReader, TrackBlocks};
use super::movie::Movie;
use crate::dovi::{NalBuf, Record, length_prefixed_units, write_real_source};
use crate::fel::compose_track_tests::DualLayerSource;
use crate::matroska::identify;
use crate::testing::{
    self, Mp4File, Mp4Sample, Mp4Track, dev_tool, ffmpeg_to_file, hevc_frame, run_mkvmerge,
    timed_text_entry, timed_text_sample,
};

/// The nanoseconds of a millisecond, mkvmerge's timestamp scale of a file
/// with video or subtitles
const MILLISECOND: i64 = 1_000_000;

/// A frame: its time, whether it is a keyframe, and its bytes
type Timed = (i64, Option<bool>, Vec<u8>);

/// What a Matroska file holds of its only track
#[derive(Debug)]
struct MatroskaTrack {
    codec_id: String,
    codec_private: Option<Vec<u8>>,
    /// Each BlockAddIDType and its extra data
    mappings: Vec<(u64, Vec<u8>)>,
    /// The timestamp scale in nanoseconds. mkvmerge takes one of about a
    /// sample for a file of audio alone
    tick: i64,
    /// The times are in ticks. A frame of a BlockGroup states no keyframe
    /// flag
    frames: Vec<Timed>,
}

/// What the reader gives of one track of an MP4
#[derive(Debug)]
struct ReadTrack {
    entry: MatroskaEntry,
    /// The times are in nanoseconds, moved as mkvmerge moves the track
    /// when it reads it alone
    frames: Vec<Timed>,
}

/// The track at `place` of the MP4 `input`, as the reader gives it alone
fn read_track(input: &Path, place: usize) -> ReadTrack {
    let file = fs::read(input).unwrap();
    let movie = Movie::read(&mut Cursor::new(&file)).unwrap();
    let track = &movie.tracks[place];
    let entry = MatroskaEntry::read(&movie, track, &mut Cursor::new(&file)).unwrap();
    let clock = TrackClock::of(track, movie.timescale, entry.packing).unwrap();
    let moved = Move::of([&clock]);
    let blocks = vec![TrackBlocks::new(
        entry.track_id,
        &clock,
        moved,
        entry.payload,
    )];
    let mut reader = FileOrderReader::new(Cursor::new(&file), movie.file_length, blocks).unwrap();
    let mut frames = Vec::new();
    while let Some(frame) = reader.next().unwrap() {
        frames.push((frame.time, Some(frame.keyframe), frame.data.to_vec()));
    }

    ReadTrack { entry, frames }
}

/// mkvmerge's Matroska of the track at `place` of `input`, alone and
/// without lacing, written into `dir`
fn mkvmerge_track(
    mkvmerge: &Path,
    input: &Path,
    place: usize,
    entry: &MatroskaEntry,
    dir: &Path,
) -> MatroskaTrack {
    let output = dir.join(format!("mkvmerge-{place}.mkv"));
    let (output_text, input_text) = (output.to_string_lossy(), input.to_string_lossy());
    let place = place.to_string();
    let only = match entry.media {
        MediaFacts::Video(_) => ["-A", "-S", "--video-tracks", &place],
        MediaFacts::Audio(_) => ["-D", "-S", "--audio-tracks", &place],
        MediaFacts::Subtitles => ["-D", "-A", "--subtitle-tracks", &place],
    };
    let options = [
        "-q",
        "--disable-lacing",
        "-M",
        "--no-chapters",
        "-o",
        &output_text,
    ];
    run_mkvmerge(mkvmerge, &[&options[..], &only, &[&input_text]].concat());
    let tracks = identify(&output).unwrap().tracks.len();
    assert_eq!(tracks, 1, "{}", output.display());

    matroska_track(&output, 0)
}

/// What the Matroska file at `path` holds of its track at `place`
fn matroska_track(path: &Path, place: usize) -> MatroskaTrack {
    let identity = identify(path).unwrap();
    let mappings = (identity.tracks[place].block_addition_mappings.iter())
        .map(|mapping| {
            (
                mapping.id_type.unwrap_or(0),
                mapping.extra_data.clone().unwrap_or_default(),
            )
        })
        .collect();
    let mut demuxer = MatroskaFile::open(BufReader::new(File::open(path).unwrap())).unwrap();
    let tick = demuxer.info().timestamp_scale().get() as i64;
    let track = &demuxer.tracks()[place];
    let number = track.track_number().get();
    let (codec_id, codec_private) = (
        track.codec_id().to_owned(),
        track.codec_private().map(<[u8]>::to_vec),
    );
    let mut frames = Vec::new();
    let mut frame = Frame::default();
    while demuxer.next_frame(&mut frame).unwrap() {
        if frame.track != number {
            continue;
        }

        frames.push((
            frame.timestamp as i64,
            frame.is_keyframe,
            frame.data.clone(),
        ));
    }

    MatroskaTrack {
        codec_id,
        codec_private,
        mappings,
        tick,
        frames,
    }
}

/// How a track may differ from mkvmerge's Matroska of it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Difference {
    /// None: the CodecID, the CodecPrivate, each frame's bytes, time and
    /// keyframe flag are mkvmerge's
    Same,
    /// mkvmerge's packetizer times the frames itself. They lie within
    /// this many ticks of the samples' times
    RetimedWithin(i64),
    /// mkvmerge's HEVC packetizer puts the configuration record's
    /// parameter sets in front of each keyframe that has none, and its SEI
    /// in front of the first frame too. The pass puts the sets there
    /// itself
    RecordInKeyframes,
    /// mkvmerge's ALAC CodecPrivate runs to the end of the sample entry,
    /// over the boxes after the `alac` box. The reader's is the 24 bytes
    /// of the ALACSpecificConfig, which mkvmerge's starts with
    AlacCookieToEntryEnd,
    /// mkvmerge copies the version of `dOps`, 0, into the OpusHead. The
    /// reader writes 1, which RFC 7845 asks for
    OpusHeadVersion,
    /// mkvmerge's MPEG-2 packetizer takes the first frame's sequence
    /// header as the CodecPrivate. The frame holds it
    SequenceHeaderAsPrivate,
    /// The reader keeps `tx3g` italics as `<i>` and `</i>`, which mkvmerge
    /// drops. mkvmerge ends a line with CR LF, which the SRT writer turns
    /// back to LF
    Italics,
}

/// `time` nanoseconds in ticks of `tick` nanoseconds, rounded to the
/// nearest, as mkvmerge rounds them
fn nearest_tick(time: i64, tick: i64) -> i64 {
    (time as f64 / tick as f64).round() as i64
}

/// The reader's frames in ticks of `tick` nanoseconds
fn in_ticks(frames: &[Timed], tick: i64) -> Vec<Timed> {
    (frames.iter())
        .map(|(time, keyframe, data)| (nearest_tick(*time, tick), *keyframe, data.clone()))
        .collect()
}

/// Asserts that the reader gives the track at `place` of `input` as
/// mkvmerge writes it alone, but for `difference`. A frame in a BlockGroup
/// states no keyframe flag, and its flag is not compared
fn assert_read_as_mkvmerge(
    mkvmerge: &Path,
    input: &Path,
    place: usize,
    difference: Difference,
    dir: &Path,
) -> ReadTrack {
    let read = read_track(input, place);
    let written = mkvmerge_track(mkvmerge, input, place, &read.entry, dir);
    let at = format!("{} track {place}", input.display());
    assert_eq!(read.entry.codec_id, written.codec_id, "{at}");
    match difference {
        Difference::SequenceHeaderAsPrivate => {
            let header = written.codec_private.as_deref().unwrap();
            assert_eq!(read.entry.codec_private, None, "{at}");
            assert!(read.frames[0].2.starts_with(header), "{at}");
        }
        Difference::OpusHeadVersion => {
            let mut head = read.entry.codec_private.clone().unwrap();
            assert_eq!(head[8], 1, "{at}");
            head[8] = 0;
            assert_eq!(Some(head), written.codec_private, "{at}");
        }
        Difference::AlacCookieToEntryEnd => {
            let cookie = read.entry.codec_private.as_deref().unwrap();
            assert_eq!(cookie.len(), 24, "{at}");
            assert!(
                written
                    .codec_private
                    .as_deref()
                    .unwrap()
                    .starts_with(cookie),
                "{at}"
            );
        }
        _ => assert_eq!(read.entry.codec_private, written.codec_private, "{at}"),
    }

    let mut ours = in_ticks(&read.frames, written.tick);
    if difference == Difference::RecordInKeyframes {
        let record = Record::parse(read.entry.codec_private.as_deref().unwrap()).unwrap();
        let length_prefixed =
            |nals: &[NalBuf]| hevc_frame(&nals.iter().map(Vec::as_slice).collect::<Vec<_>>());
        let sets = length_prefixed(&record.parameter_sets);
        let seis = length_prefixed(&record.prefix_seis);
        for (n, (_, keyframe, data)) in ours.iter_mut().enumerate() {
            let (nals, _) = length_prefixed_units(data, 4);
            let has_sets =
                (nals.iter()).any(|nal| matches!(nal[0] >> 1, NAL_VPS | NAL_SPS | NAL_PPS));
            match (n, *keyframe == Some(true) && !has_sets) {
                (0, true) => *data = [&sets[..], &seis, data].concat(),
                (_, true) => *data = [&sets[..], data].concat(),
                _ => {}
            }
        }
    }

    assert_eq!(ours.len(), written.frames.len(), "{at}");
    for (n, (ours, theirs)) in ours.iter().zip(&written.frames).enumerate() {
        let (data, written_data) = match difference {
            Difference::Italics => {
                let text = String::from_utf8_lossy(&ours.2);
                let written_text = String::from_utf8_lossy(&theirs.2);
                let plain = text.replace("<i>", "").replace("</i>", "");
                (
                    plain.into_bytes(),
                    written_text.replace('\r', "").into_bytes(),
                )
            }
            _ => (ours.2.clone(), theirs.2.clone()),
        };
        assert!(data == written_data, "{at}, frame {n}: the bytes differ");
        match difference {
            Difference::RetimedWithin(ticks) => {
                let (time, written_time) = (ours.0, theirs.0);
                let apart = (time - written_time).abs();
                assert!(
                    apart <= ticks,
                    "{at}, frame {n}: {time} against {written_time}"
                );
            }
            _ => assert_eq!(ours.0, theirs.0, "{at}, frame {n}"),
        }

        if theirs.1.is_some() {
            assert_eq!(ours.1, theirs.1, "{at}, frame {n}");
        }
    }

    read
}

/// ffmpeg's tone of `seconds` at `rate`, in `layout`, as ffmpeg's inputs
fn tone(seconds: u32, rate: u32, layout: &str) -> Vec<String> {
    let source = format!("sine=frequency=440:sample_rate={rate}:duration={seconds}");
    let to_layout = format!("aformat=channel_layouts={layout}");

    ["-f", "lavfi", "-i", &source, "-af", &to_layout]
        .map(str::to_owned)
        .to_vec()
}

#[test]
fn an_mp4_of_hevc_aac_and_timed_text_is_read_as_mkvmerge_writes_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let subtitles = dir.path().join("in.srt");
    let cues = concat!(
        "1\n00:00:00,200 --> 00:00:00,900\n<i>One</i> two\n\n",
        "2\n00:00:01,100 --> 00:00:01,600\nThree\n",
    );
    fs::write(&subtitles, cues).unwrap();
    let subtitles = subtitles.to_string_lossy().into_owned();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24000/1001",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=2",
        "-i",
        &subtitles,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:s",
        "-frames:v",
        "48",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "log-level=error:keyint=12:min-keyint=12",
        "-c:a",
        "aac",
        "-c:s",
        "mov_text",
    ];
    let input = ffmpeg_to_file(dir.path(), "in.mp4", &args);

    let keyframes = Difference::RecordInKeyframes;
    let video = assert_read_as_mkvmerge(&mkvmerge, &input, 0, keyframes, dir.path());
    assert_eq!(video.frames.len(), 48);
    // mkvmerge's AAC packetizer counts the frames' samples from the first
    assert_read_as_mkvmerge(
        &mkvmerge,
        &input,
        1,
        Difference::RetimedWithin(2),
        dir.path(),
    );
    let text = assert_read_as_mkvmerge(&mkvmerge, &input, 2, Difference::Italics, dir.path());
    let cues: Vec<String> = (text.frames.iter())
        .map(|(_, _, data)| String::from_utf8_lossy(data).into_owned())
        .collect();
    assert_eq!(cues, ["<i>One</i> two", "Three"]);
}

#[test]
fn a_dolby_vision_mp4_is_read_as_mkvmerge_writes_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_real_source(&testing::ffmpeg(), &mkvmerge, dir.path(), &[]);
    let source = dir.path().join("source.mkv").to_string_lossy().into_owned();
    // the muxer writes the Dolby Vision record only as unofficial
    let args = ["-i", &source, "-c", "copy", "-strict", "unofficial"];
    let input = ffmpeg_to_file(dir.path(), "dv.mp4", &args);

    let read = read_track(&input, 0);
    let written = mkvmerge_track(&mkvmerge, &input, 0, &read.entry, dir.path());
    let record = read.entry.dolby_vision.as_ref().unwrap();
    assert_eq!(record.record.profile, 8);
    let mapping = record.mapping().unwrap();
    assert_eq!(written.mappings, [(mapping.id_type, mapping.extra_data)]);
    assert_read_as_mkvmerge(&mkvmerge, &input, 0, Difference::Same, dir.path());
}

#[test]
fn audio_in_mp4_is_read_as_mkvmerge_writes_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let cases: [(&str, &str, &[&str], Difference); 6] = [
        ("ac3.mp4", "5.1", &["-c:a", "ac3"], Difference::Same),
        ("eac3.mp4", "5.1", &["-c:a", "eac3"], Difference::Same),
        ("flac.mp4", "stereo", &["-c:a", "flac"], Difference::Same),
        (
            "alac.mp4",
            "stereo",
            &["-c:a", "alac"],
            Difference::AlacCookieToEntryEnd,
        ),
        (
            "opus.mp4",
            "stereo",
            &["-c:a", "libopus"],
            Difference::OpusHeadVersion,
        ),
        ("mp2.mp4", "stereo", &["-c:a", "mp2"], Difference::Same),
    ];
    for (name, layout, codec, difference) in cases {
        let input = tone(1, 48000, layout);
        let args: Vec<&str> = input
            .iter()
            .map(String::as_str)
            .chain(codec.iter().copied())
            .collect();
        let file = ffmpeg_to_file(dir.path(), name, &args);
        assert_read_as_mkvmerge(&mkvmerge, &file, 0, difference, dir.path());
    }
}

#[test]
fn pcm_in_quicktime_is_read_as_mkvmerge_writes_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for (name, codec, codec_id) in [
        ("sowt.mov", "pcm_s16le", "A_PCM/INT/LIT"),
        ("twos.mov", "pcm_s16be", "A_PCM/INT/BIG"),
    ] {
        let input = tone(1, 48000, "stereo");
        let args: Vec<&str> = (input.iter().map(String::as_str))
            .chain(["-c:a", codec])
            .collect();
        let file = ffmpeg_to_file(dir.path(), name, &args);
        let read = read_track(&file, 0);
        assert_eq!(read.entry.codec_id, codec_id, "{name}");
        let written = mkvmerge_track(&mkvmerge, &file, 0, &read.entry, dir.path());
        // mkvmerge turns big-endian samples little-endian, under its own ID
        let mut ours: Vec<u8> = read
            .frames
            .iter()
            .flat_map(|(_, _, data)| data.clone())
            .collect();
        if codec_id == "A_PCM/INT/BIG" {
            super::payload::swap_bytes(&mut ours, 2);
        }

        let theirs: Vec<u8> = written
            .frames
            .iter()
            .flat_map(|(_, _, data)| data.clone())
            .collect();
        assert_eq!(written.codec_id, "A_PCM/INT/LIT", "{name}");
        assert!(ours == theirs, "{name}: the samples differ");
        assert_eq!(
            in_ticks(&read.frames, written.tick)[0].0,
            written.frames[0].0,
            "{name}"
        );
    }
}

/// mkvmerge writes TrueHD, ISO PCM and QuickTime's float PCM as
/// `A_QUICKTIME`, and big-endian `in24` as little-endian. The reader gives
/// each its own ID, and the samples' bytes, big-endian floats swapped
#[test]
fn the_tracks_mkvmerge_mislabels_get_their_ids_from_the_reader() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let swapped = |width| Some(width);
    let cases = [
        ("truehd.mp4", "truehd", "A_TRUEHD", "A_QUICKTIME", None),
        (
            "ipcm.mp4",
            "pcm_s16le",
            "A_PCM/INT/LIT",
            "A_QUICKTIME",
            None,
        ),
        (
            "fpcm.mp4",
            "pcm_f32le",
            "A_PCM/FLOAT/IEEE",
            "A_QUICKTIME",
            None,
        ),
        (
            "fl32.mov",
            "pcm_f32be",
            "A_PCM/FLOAT/IEEE",
            "A_QUICKTIME",
            swapped(4),
        ),
        (
            "fl64.mov",
            "pcm_f64be",
            "A_PCM/FLOAT/IEEE",
            "A_QUICKTIME",
            swapped(8),
        ),
        (
            "in24.mov",
            "pcm_s24be",
            "A_PCM/INT/BIG",
            "A_PCM/INT/LIT",
            None,
        ),
    ];
    for (name, codec, codec_id, mislabel, width) in cases {
        let input = tone(1, 48000, "stereo");
        let codec = ["-c:a", codec, "-strict", "experimental"];
        let args: Vec<&str> = input.iter().map(String::as_str).chain(codec).collect();
        let file = ffmpeg_to_file(dir.path(), name, &args);
        let read = read_track(&file, 0);
        assert_eq!(read.entry.codec_id, codec_id, "{name}");
        let written = mkvmerge_track(&mkvmerge, &file, 0, &read.entry, dir.path());
        assert_eq!(written.codec_id, mislabel, "{name}");

        // mkvmerge passes the samples through as they are
        let mut ours: Vec<u8> = read
            .frames
            .iter()
            .flat_map(|(_, _, data)| data.clone())
            .collect();
        if let Some(width) = width {
            super::payload::swap_bytes(&mut ours, width);
        }

        let theirs: Vec<u8> = written
            .frames
            .iter()
            .flat_map(|(_, _, data)| data.clone())
            .collect();
        assert!(ours == theirs, "{name}: the samples differ");
    }

    let input = tone(1, 48000, "5.1");
    let codec = ["-c:a", "dca", "-strict", "experimental"];
    let args: Vec<&str> = input.iter().map(String::as_str).chain(codec).collect();
    let file = ffmpeg_to_file(dir.path(), "dts.mp4", &args);
    assert_read_as_mkvmerge(&mkvmerge, &file, 0, Difference::Same, dir.path());
}

#[test]
fn av1_and_mpeg2_in_mp4_are_read_as_mkvmerge_writes_them() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24",
        "-frames:v",
        "24",
    ];
    let av1 = ["-c:v", "libsvtav1", "-preset", "12", "-g", "12"];
    let file = ffmpeg_to_file(dir.path(), "av1.mp4", &[&picture[..], &av1].concat());
    assert_read_as_mkvmerge(&mkvmerge, &file, 0, Difference::Same, dir.path());

    let mpeg2 = ["-c:v", "mpeg2video", "-g", "6", "-bf", "2"];
    let file = ffmpeg_to_file(dir.path(), "mpeg2.mp4", &[&picture[..], &mpeg2].concat());
    let header = Difference::SequenceHeaderAsPrivate;
    assert_read_as_mkvmerge(&mkvmerge, &file, 0, header, dir.path());
}

#[test]
fn a_built_timed_text_track_of_styles_and_empty_samples_is_read_as_mkvmerge_writes_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let samples = [
        (timed_text_sample("", &[]), 200),
        (timed_text_sample("Lyrics", &[(0, 6)]), 700),
        (timed_text_sample("", &[]), 300),
        (
            timed_text_sample("Said off\nscreen", &[(4, 7), (9, 15)]),
            1500,
        ),
        (timed_text_sample("", &[]), 1000),
    ];
    let samples = (samples.iter())
        .map(|(bytes, ms)| Mp4Sample::new(bytes, *ms))
        .collect();
    let mut track = Mp4Track::new(1, b"sbtl", timed_text_entry(), 1000, samples);
    track.width = 320;
    track.height = 60;
    let input = dir.path().join("text.mp4");
    fs::write(&input, Mp4File::new(vec![track]).bytes()).unwrap();

    let read = assert_read_as_mkvmerge(&mkvmerge, &input, 0, Difference::Italics, dir.path());
    let cues: Vec<String> = (read.frames.iter())
        .map(|(_, _, data)| String::from_utf8_lossy(data).into_owned())
        .collect();
    assert_eq!(cues, ["<i>Lyrics</i>", "Said<i> of</i>f\n<i>screen</i>"]);
    let times: Vec<i64> = read
        .frames
        .iter()
        .map(|(time, ..)| time / MILLISECOND)
        .collect();
    assert_eq!(times, [200, 1200]);
}

/// The linked ffmpeg copies a profile 7 Matroska source, its EL in band,
/// into an MP4
#[test]
fn a_profile_7_mp4_with_its_el_in_band_is_read_as_mkvmerge_writes_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&testing::ffmpeg(), dir.path());
    let source = source.path.to_string_lossy().into_owned();
    let input = ffmpeg_to_file(dir.path(), "p7.mp4", &["-i", &source, "-c", "copy"]);

    let keyframes = Difference::RecordInKeyframes;
    let read = assert_read_as_mkvmerge(&mkvmerge, &input, 0, keyframes, dir.path());
    let with_el = read.frames.iter().filter(|(_, _, data)| {
        let (nals, _) = length_prefixed_units(data, 4);
        nals.iter().any(|nal| nal[0] >> 1 == NAL_UNSPEC63)
    });
    assert_eq!(with_el.count(), read.frames.len());
}

/// mkvmerge's edit rule and its move, on each shape of a video track's
/// edit list. mkvmerge reads the video alone, so the move is the video's
#[test]
fn each_shape_of_edit_list_is_timed_as_mkvmerge_times_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for shape in edit_shapes(dir.path()) {
        let keyframes = Difference::RecordInKeyframes;
        let read = assert_read_as_mkvmerge(&mkvmerge, &shape.file, 0, keyframes, dir.path());
        assert_eq!(read.frames.len(), 72, "{}", shape.name);
    }
}

/// mkvmerge's move over a file's video and audio, which it reads together:
/// the earliest time of the two, the primed AAC's, moves the video's times
#[test]
fn the_move_over_video_and_audio_is_mkvmerges() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut beside_audio = 0;
    for shape in edit_shapes(dir.path()) {
        let file = fs::read(&shape.file).unwrap();
        let movie = Movie::read(&mut Cursor::new(&file)).unwrap();
        if movie.tracks.len() < 2 {
            continue;
        }

        let entries: Vec<MatroskaEntry> = (movie.tracks.iter())
            .map(|track| MatroskaEntry::read(&movie, track, &mut Cursor::new(&file)).unwrap())
            .collect();
        let clocks: Vec<TrackClock> = (movie.tracks.iter().zip(&entries))
            .map(|(track, entry)| TrackClock::of(track, movie.timescale, entry.packing).unwrap())
            .collect();
        let moved = Move::of(&clocks);
        assert!(moved.nanos > 0, "{}", shape.name);

        let output = dir.path().join("beside-audio.mkv");
        let (output_text, input_text) = (output.to_string_lossy(), shape.file.to_string_lossy());
        let options = [
            "-q",
            "--disable-lacing",
            "-S",
            "-M",
            "--no-chapters",
            "-o",
            &output_text,
            &input_text,
        ];
        run_mkvmerge(&mkvmerge, &options);
        // the video's trak comes first
        let written = matroska_track(&output, 0);
        let ours: Vec<i64> = (clocks[0].blocks(moved))
            .map(|block| nearest_tick(block.time, written.tick))
            .collect();
        let theirs: Vec<i64> = written.frames.iter().map(|(time, ..)| *time).collect();
        assert_eq!(ours, theirs, "{}", shape.name);
        beside_audio += 1;
    }

    assert_eq!(
        beside_audio, 3,
        "three shapes put the video beside primed AAC"
    );
}
