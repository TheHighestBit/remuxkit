use std::fs;
use std::path::{Path, PathBuf};
use std::slice::from_ref;

use mp4ameta::{Img, ImgFmt, Tag};

use super::mkvmerge_move::mkvmerge_move_nanos;
use super::tests::{run_clean, whole_job_tools};
use super::transform::{Converted, lower};
use super::{encode, remux};
use crate::backends::mkvmerge;
use crate::dovi::StreamFormat;
use crate::probe::{self, MediaInfo, Mp4Facts, Mp4Refusal, Track, TrackKind, UnreadByMkvmerge};
use crate::spec::{
    AttachmentSelection, AudioCodec, AudioEncode, AudioIntents, Edit, Encode, Intents, RemuxSpec,
    TrackRef, TrackSync, TrackTransform, VideoIntents,
};
use crate::testing::{
    attachment, audio, ffmpeg_to_file, info, plan_context, probed, run_mkvmerge, subtitle, video,
    x265_encode,
};
use crate::tools::Tools;

const MP4_FORMAT: &str = "mov,mp4,m4a,3gp,3g2,mj2";

/// The start of ffmpeg's AAC after its edit, in nanoseconds: 1024 samples
/// of priming at 48 kHz before 0
const PRIMED_AAC_START: i64 = -21_333_333;

/// What the reader says of a track whose kept blocks start at
/// `start_nanos`
fn timed(start_nanos: i64) -> Mp4Facts {
    Mp4Facts {
        start_nanos: Some(start_nanos),
        first_block_nanos: Some(start_nanos),
        timed: true,
        ..Mp4Facts::refused(Mp4Refusal::NotHevcOrAv1)
    }
}

/// What the reader says of a track whose edit list it refuses: two media
/// edits, say
fn untimed() -> Mp4Facts {
    Mp4Facts::refused(Mp4Refusal::NotHevcOrAv1)
}

/// The probe of an MP4 file with a cover and `tracks`. The reader says
/// `facts` of each track, in order
fn mp4_with_facts(tracks: Vec<Track>, facts: &[Mp4Facts]) -> MediaInfo {
    let mut probe = info(tracks);
    probe.container.format = Some(MP4_FORMAT.to_owned());
    probe.attachments.push(attachment(1));
    for (track, &facts) in probe.tracks.iter_mut().zip(facts) {
        track.common_mut().unwrap().mp4 = Some(facts);
    }

    probe
}

/// The probe of an MP4 file with a cover and `tracks`. The reader starts
/// each track at the nanoseconds of its place in `starts`
fn mp4_of(tracks: Vec<Track>, starts: &[i64]) -> MediaInfo {
    let facts: Vec<Mp4Facts> = starts.iter().map(|&start| timed(start)).collect();

    mp4_with_facts(tracks, &facts)
}

/// mkvmerge's arguments for the job of `spec` on `probe`, lowered with
/// `converted` and `scratches`
fn lowered_args(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    converted: &[Converted],
    scratches: &[encode::Scratch],
) -> Vec<String> {
    let lowered = lower(spec, from_ref(probe), converted, scratches, &[]);
    let args = mkvmerge::args(
        &lowered.spec,
        &lowered.probes,
        &lowered.scratch_matroska,
        &lowered.moved_ms,
        &lowered.timestamps,
        &lowered.disabled,
    );

    (args.iter())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// mkvmerge's arguments for the job that keeps every track of `probe`
fn keeping_all_args(probe: &MediaInfo) -> Vec<String> {
    let spec = RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv");

    lowered_args(&spec, probe, &[], &[])
}

/// How many inputs of `args` read `file`
fn times_read(args: &[String], file: &str) -> usize {
    args.iter().filter(|arg| *arg == file).count()
}

/// The value of `option` in `args`, each time it is given
fn values<'a>(args: &'a [String], option: &str) -> Vec<&'a str> {
    (args.windows(2))
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
        .collect()
}

/// The `--track-order` of `args`
fn track_order(args: &[String]) -> &str {
    values(args, "--track-order")[0]
}

/// The video of a primed MP4 starts at 0, its AAC 21 ms before. The video
/// is read alone, and its input is moved to where the move of all three
/// tracks puts it. The input of the AAC and the text brings the cover and
/// the chapters, as the file's own input does
#[test]
fn an_mp4_video_beside_its_audio_and_text_is_read_in_an_input_of_its_own() {
    let probe = mp4_of(
        vec![video(0), audio(1), subtitle(2)],
        &[0, PRIMED_AAC_START, 0],
    );

    assert_eq!(
        keeping_all_args(&probe),
        [
            "--output",
            "out.mkv",
            // the file's own input
            "--no-video",
            "--audio-tracks",
            "1",
            "--subtitle-tracks",
            "2",
            "in.mp4",
            // the video's input
            "--video-tracks",
            "0",
            "--no-audio",
            "--no-subtitles",
            "--no-chapters",
            "--no-attachments",
            "--no-global-tags",
            "--sync",
            "0:21",
            "in.mp4",
            "--track-order",
            "1:0,0:1,0:2",
        ]
    );
}

/// The video's own input moves it by the move of the whole file. The
/// file's own input takes the sync
#[test]
fn an_mp4_video_that_starts_first_gives_its_sync_to_the_other_input() {
    let probe = mp4_of(vec![video(0), audio(1)], &[-83_416_666, 0]);

    assert_eq!(values(&keeping_all_args(&probe), "--sync"), ["1:83"]);
}

#[test]
fn an_mp4_video_kept_alone_is_read_in_one_input() {
    let probe = mp4_of(vec![video(0), audio(1)], &[0, PRIMED_AAC_START]);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    spec.select_tracks(&[TrackRef::input(0)]).unwrap();

    assert_eq!(
        lowered_args(&spec, &probe, &[], &[]),
        [
            "--output",
            "out.mkv",
            "--video-tracks",
            "0",
            "--no-audio",
            "--no-subtitles",
            "in.mp4",
            "--track-order",
            "0:0",
        ]
    );
}

/// mkvmerge does not read QuickTime text. The video is the only track it
/// reads of the file
#[test]
fn an_mp4_video_beside_a_track_mkvmerge_does_not_read_is_read_in_one_input() {
    let text = Mp4Facts {
        unread_by_mkvmerge: Some(UnreadByMkvmerge::QuickTimeText),
        ..timed(500_000_000)
    };
    let probe = mp4_with_facts(vec![video(0), subtitle(1)], &[timed(0), text]);

    assert_eq!(times_read(&keeping_all_args(&probe), "in.mp4"), 1);
}

/// A converted video comes from a scratch file. mkvmerge reads the MP4
/// once, for the other tracks
#[test]
fn an_mp4_video_converted_into_a_scratch_file_leaves_the_file_one_input() {
    let probe = mp4_of(vec![video(0), audio(1)], &[0, 0]);
    let spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    let converted = Converted {
        track: TrackRef::input(0),
        stream: "out.mkv.remuxkit-tmp.0.hevc".into(),
        format: StreamFormat::Raw,
        timestamps: Some("out.mkv.remuxkit-tmp.1.txt".into()),
    };

    let args = lowered_args(&spec, &probe, from_ref(&converted), &[]);
    assert_eq!(times_read(&args, "in.mp4"), 1, "{args:?}");
    assert_eq!(track_order(&args), "1:0,0:1");
}

/// An encoded video comes from a scratch file. mkvmerge reads the MP4
/// once, for the other tracks
#[test]
fn an_mp4_video_encoded_into_a_scratch_file_leaves_the_file_one_input() {
    let probe = mp4_of(vec![video(0), audio(1)], &[0, 0]);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    spec.transforms = vec![TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::Video(VideoIntents {
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        }),
    }];
    let scratch = encode::Scratch {
        path: "out.mkv.remuxkit-tmp.0.mkv".into(),
        offset_micros: 0,
        tracks: vec![(TrackRef::input(0), Encode::Video(x265_encode()))],
    };

    let args = lowered_args(&spec, &probe, &[], from_ref(&scratch));
    assert_eq!(times_read(&args, "in.mp4"), 1, "{args:?}");
}

/// Each option names its track by the track's id in its own input. Two
/// videos each get an input. The file's own input keeps the cover choice,
/// counted from 0 as mkvmerge counts an MP4's covers
#[test]
fn each_track_of_an_mp4_takes_its_options_in_its_own_input() {
    let mut probe = mp4_of(
        vec![video(0), video(1), audio(2), subtitle(3)],
        &[0, 0, 0, 0],
    );
    probe.attachments.push(attachment(2));
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    spec.select_tracks(&[0, 2, 1, 3].map(TrackRef::input))
        .unwrap();
    spec.keep_chapters = false;
    spec.attachments = vec![AttachmentSelection::Keep(2)];
    let [first, sound, second, text] = &mut spec.tracks[..] else {
        unreachable!("four tracks")
    };

    first.name = Edit::Set("Main".to_owned());
    first.default = Some(true);
    second.language = Some("de".to_owned());
    sound.commentary = Some(true);
    text.forced = Some(true);
    spec.transforms = vec![TrackTransform {
        track: TrackRef::input(2),
        intents: Intents::of(TrackKind::Audio).with_sync(Some(TrackSync {
            shift_ms: -80,
            stretch: None,
        })),
    }];

    assert_eq!(
        lowered_args(&spec, &probe, &[], &[]),
        [
            "--output",
            "out.mkv",
            // the file's own input
            "--no-video",
            "--audio-tracks",
            "2",
            "--subtitle-tracks",
            "3",
            "--no-chapters",
            "--attachments",
            "1",
            "--commentary-flag",
            "2:1",
            "--sync",
            "2:-80",
            "--forced-display-flag",
            "3:1",
            "in.mp4",
            // the first video's input
            "--video-tracks",
            "0",
            "--no-audio",
            "--no-subtitles",
            "--no-chapters",
            "--no-attachments",
            "--no-global-tags",
            "--default-track-flag",
            "0:1",
            "--track-name",
            "0:Main",
            "in.mp4",
            // the second video's input
            "--video-tracks",
            "1",
            "--no-audio",
            "--no-subtitles",
            "--no-chapters",
            "--no-attachments",
            "--no-global-tags",
            "--language",
            "1:de",
            "in.mp4",
            "--track-order",
            "1:0,0:2,2:1,0:3",
        ]
    );
}

#[test]
fn an_mp4_of_two_videos_alone_keeps_the_first_in_its_own_input() {
    let probe = mp4_of(vec![video(0), video(1)], &[0, 0]);

    let args = keeping_all_args(&probe);
    assert_eq!(times_read(&args, "in.mp4"), 2, "{args:?}");
    assert_eq!(track_order(&args), "0:0,1:1");
}

/// mkvmerge's MPEG-TS and Matroska readers end each track with its own
/// packets. Their files stay one input
#[test]
fn a_video_of_matroska_or_mpeg_ts_is_read_with_its_file() {
    for format in ["matroska,webm", "mpegts"] {
        let mut probe = info(vec![video(0), audio(1)]);
        probe.container.format = Some(format.to_owned());
        let spec = RemuxSpec::keeping_all(&probe, "in.file", "out.mkv");
        let args = lowered_args(&spec, &probe, &[], &[]);
        assert_eq!(times_read(&args, "in.file"), 1, "{format}: {args:?}");
    }
}

/// The reader refuses the AAC's two media edits. mkvmerge moves the file
/// by a start the reader does not give. The file stays one input
#[test]
fn an_mp4_whose_audio_the_reader_does_not_time_is_read_in_one_input() {
    let probe = mp4_with_facts(vec![video(0), audio(1)], &[timed(0), untimed()]);

    let args = keeping_all_args(&probe);
    assert_eq!(times_read(&args, "in.mp4"), 1, "{args:?}");
    assert_eq!(values(&args, "--sync"), Vec::<&str>::new());
}

/// A cut starts the video a second before 0. The two inputs would take a
/// sync of a second earlier, which drops the frames before 0
#[test]
fn a_cut_mp4_video_beside_an_audio_the_reader_does_not_time_is_read_in_one_input() {
    let probe = mp4_with_facts(
        vec![video(0), audio(1)],
        &[timed(-1_000_000_000), untimed()],
    );

    let args = keeping_all_args(&probe);
    assert_eq!(times_read(&args, "in.mp4"), 1, "{args:?}");
    assert_eq!(values(&args, "--sync"), Vec::<&str>::new());
}

/// The reader does not time the AAC, which is encoded into a scratch file.
/// ffprobe starts the cut video at 0.5 s and the AAC at 0. The job's move
/// comes from ffprobe's starts, made longer to start the video's first
/// frame at 0. The reader starts that frame a second before 0, which
/// ffprobe's start hides. mkvmerge moves the copied video by as much, so
/// it takes no sync. The encode of the AAC takes the job's move
#[test]
fn a_cut_mp4_video_beside_an_encoded_audio_the_reader_does_not_time_takes_no_sync() {
    let mut probe = mp4_with_facts(
        vec![video(0), audio(1)],
        &[timed(-1_000_000_000), untimed()],
    );
    for (track, start) in probe.tracks.iter_mut().zip([0.5, 0.0]) {
        track.common_mut().unwrap().start_secs = Some(start);
    }

    let flac = AudioEncode {
        codec: AudioCodec::Flac,
        bitrate_kbps: None,
        downmix: None,
    };
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    spec.transforms = vec![TrackTransform {
        track: TrackRef::input(1),
        intents: Intents::Audio(AudioIntents {
            encode: Some(flac),
            sync: None,
        }),
    }];
    let scratch = encode::Scratch {
        path: "out.mkv.remuxkit-tmp.0.mkv".into(),
        offset_micros: 0,
        tracks: vec![(TrackRef::input(1), Encode::Audio(flac))],
    };

    let args = lowered_args(&spec, &probe, &[], from_ref(&scratch));
    assert_eq!(values(&args, "--sync"), Vec::<&str>::new());
    assert_eq!(mkvmerge_move_nanos(&spec, &probe, 0), 1_000_000_000);
}

#[test]
fn an_mp4_the_reader_does_not_read_is_read_in_one_input() {
    let mut probe = info(vec![video(0), audio(1)]);
    probe.container.format = Some(MP4_FORMAT.to_owned());
    probe.container.mp4_reader_failure = Some("the file is cut short".to_owned());

    assert_eq!(times_read(&keeping_all_args(&probe), "in.mp4"), 1);
}

/// The reader refuses a fragmented file. mkvmerge reads it
#[test]
fn a_fragmented_mp4_is_read_in_one_input() {
    let dir = tempfile::tempdir().unwrap();
    let picture = ["-f", "lavfi", "-i", "testsrc=size=64x64:rate=25:duration=1"];
    let sound = ["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=1"];
    let fragmented = [
        "-c:v",
        "mpeg4",
        "-c:a",
        "aac",
        "-movflags",
        "frag_keyframe+empty_moov",
    ];
    let args = [&picture[..], &sound, &fragmented].concat();
    let path = ffmpeg_to_file(dir.path(), "frag.mp4", &args);
    let probe = probed(&path);
    // the plan reads none of the reader's facts of a fragmented file
    assert!(probe.container.mp4_fragmented);
    assert!(probe.selectable().all(|(_, common)| common.mp4.is_none()));

    let spec = RemuxSpec::keeping_all(&probe, &path, dir.path().join("out.mkv"));
    let args = lowered_args(&spec, &probe, &[], &[]);
    assert_eq!(times_read(&args, &path.to_string_lossy()), 1, "{args:?}");
}

/// The subtitles of `cue.srt`: one cue, from 0.2 to 0.8 s
const CUE: &str = "1\n00:00:00,200 --> 00:00:00,800\nOne\n";

/// A title, a comment, which mkvmerge keeps as a global tag, and two
/// chapters
const METADATA: &str = ";FFMETADATA1\ntitle=Clip\ncomment=Note\n\
    [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1500\ntitle=One\n\
    [CHAPTER]\nTIMEBASE=1/1000\nSTART=1500\nEND=3000\ntitle=Two\n";

/// The frames of `gop_mp4`'s video
const GOP_FRAMES: u64 = 72;

/// ffmpeg's MP4 of 72 frames of HEVC with B-frames and a keyframe every 24,
/// AAC at 48 kHz as ffmpeg writes it by default, and `CUE` as timed text,
/// with `METADATA` and a cover, written into `dir`. The text ends 2.2 s
/// before the video
fn gop_mp4(dir: &Path) -> PathBuf {
    let text = |name: &str| dir.join(name).to_string_lossy().into_owned();
    fs::write(dir.join("cue.srt"), CUE).unwrap();
    fs::write(dir.join("metadata.txt"), METADATA).unwrap();
    let inputs = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24",
        "-f",
        "lavfi",
        "-i",
        "sine=sample_rate=48000:duration=3",
        "-i",
        &text("cue.srt"),
        "-i",
        &text("metadata.txt"),
    ];
    let maps = ["-map", "0:v", "-map", "1:a", "-map", "2:s"];
    let metadata = ["-map_metadata", "3", "-map_chapters", "3"];
    let x265 = "log-level=error:keyint=24:min-keyint=24:bframes=3";
    let codecs = [
        "-frames:v",
        "72",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        x265,
        "-c:a",
        "aac",
        "-c:s",
        "mov_text",
    ];
    let args = [&inputs[..], &maps, &metadata, &codecs].concat();
    let path = ffmpeg_to_file(dir, "gop.mp4", &args);

    let mut tag = Tag::read_from_path(&path).unwrap();
    tag.add_artwork(Img::new(ImgFmt::Png, vec![2; 30]));
    tag.write_to_path(&path).unwrap();

    path
}

/// What mkvmerge identifies in the Matroska file `file` beside its tracks:
/// the title, the chapters, the global tags and the attachments
fn file_level_items(mkvmerge: &Path, file: &Path) -> serde_json::Value {
    let (identified, _) = run_mkvmerge(mkvmerge, &["-J", &file.to_string_lossy()]);
    let identified: serde_json::Value = serde_json::from_str(&identified).unwrap();
    let attachments = identified["attachments"].as_array().unwrap();

    serde_json::json!([
        identified["container"]["properties"]["title"],
        identified["chapters"],
        identified["global_tags"],
        attachments
            .iter()
            .map(|a| &a["file_name"])
            .collect::<Vec<_>>(),
    ])
}

/// The first block time of each track of `file`, in seconds, and the
/// frames of its video
async fn starts_and_frames(tools: &Tools, file: &Path) -> (Vec<Option<f64>>, Option<u64>) {
    let info = probe::probe_with(tools, file).await.unwrap();
    let starts = (info.selectable()).map(|(_, common)| common.start_secs);

    (starts.collect(), info.video(0).unwrap().common.frames)
}

/// Runs with MKVToolNix in tools/. A plain remux of the file loses the
/// video's last GOP, since the text ends first. The job reads the video
/// alone and writes all 72 frames. Each track starts where the plain remux
/// starts it. The file's title, chapters, tag and cover come once. Verify
/// counts the video's frames, and fails the plain remux for those it lacks
#[tokio::test]
async fn a_remux_of_an_mp4_keeps_the_videos_last_gop() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let source = gop_mp4(dir.path());
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    assert_eq!(probe.video(0).unwrap().common.frames, Some(GOP_FRAMES));
    let output = dir.path().join("out.mkv");
    let spec = RemuxSpec::keeping_all(&probe, &source, &output);
    run_clean(&tools, &spec).await;

    let source_text = source.to_string_lossy().into_owned();
    let mkvmerge_remux = |name: &str, options: &[&str]| {
        let remuxed = dir.path().join(name);
        let remuxed_text = remuxed.to_string_lossy().into_owned();
        let args = [&["-q", "-o", &remuxed_text], options, &[&source_text]].concat();
        run_mkvmerge(&tools.mkvmerge, &args);

        remuxed
    };
    let plain = mkvmerge_remux("plain.mkv", &[]);
    let video_alone = mkvmerge_remux("video-alone.mkv", &["-A", "-S"]);

    let (starts, frames) = starts_and_frames(&tools, &output).await;
    let (plain_starts, plain_frames) = starts_and_frames(&tools, &plain).await;
    let (_, alone_frames) = starts_and_frames(&tools, &video_alone).await;
    assert_eq!(starts, plain_starts);
    assert_eq!(starts[0], Some(0.021), "the video after the AAC's priming");
    assert_eq!((frames, alone_frames), (Some(GOP_FRAMES), Some(GOP_FRAMES)));
    assert!(plain_frames < Some(GOP_FRAMES), "{plain_frames:?}");
    assert_eq!(
        file_level_items(&tools.mkvmerge, &output),
        file_level_items(&tools.mkvmerge, &plain)
    );
    assert_eq!(
        file_level_items(&tools.mkvmerge, &output),
        serde_json::json!([
            "Clip",
            [{"num_entries": 2}],
            [{"num_entries": 2}],
            ["cover.png"]
        ])
    );

    let lost_gop = probe::probe_with(&tools, &plain).await.unwrap();
    let found = remux::verify(&spec, &plan_context(&probe), &lost_gop, &[]);
    let frames = found.iter().find(|divergence| divergence.field == "frames");
    let frames = frames.map(|divergence| (divergence.track, divergence.expected.as_str()));
    assert_eq!(frames, Some((Some(0), "72")), "{found:?}");
}
