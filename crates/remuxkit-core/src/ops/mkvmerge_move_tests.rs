use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::slice::from_ref;

use super::fed_by_the_mux;
use super::mkvmerge_move::output_move_nanos;
use super::mp4_carry_tests::picked_steps;
use super::mp4_pass_tests::mp4_of;
use super::tests::{render, run_clean, whole_job_tools};
use super::video_encode_tests::{encoding, film, kept_by_mkvmerge, with_the_audio_synced};
use super::{Step, compile, graph, remux};
use crate::dovi::{AMF_SPS, Nal};
use crate::mp4::EntryRefusal;
use crate::mp4::{EditList, MatroskaEntry, Move, Movie, TrackClock};
use crate::probe::{self, FragmentedTrack, MediaInfo, Mp4Facts, Mp4Refusal, TrackKind, Uncarried};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, Extraction, Intents, Preset, RemuxSpec,
    TrackRef, TrackTransform, VideoEncode, VideoIntents, X265Preset,
};
use crate::static_hdr10::tests::P3_1000_PROBED;
use crate::testing::{
    Mp4Edit, Mp4File, Mp4Sample, Mp4Track, audio, esds, ffmpeg_to_file, hdr10, hevc_frame, hvcc,
    mp4_box, nvenc_encode, plan_context, probed, run_mkvmerge, sample_entry, sound_entry, subtitle,
    timed_text_entry, timed_text_sample, visual_entry, with_track_edits, x265_encode,
};
use crate::tools::Tools;
use crate::warnings::{Warning, warnings};

const VIDEO: TrackRef = TrackRef::input(0);
const AUDIO: TrackRef = TrackRef::input(1);

/// The move of a primed AAC's file: the AAC's 1024 samples of priming at
/// 48 kHz, which its edit list starts before 0
const PRIMING_NANOS: i64 = 21_333_333;

const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10];
const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];

/// ffmpeg's MP4 of a second of HEVC with B-frames, and of AAC at 48 kHz,
/// as ffmpeg writes one by default, written into `dir`. The video is one
/// GOP. Its edit list starts at its first shown frame. The audio's leaves
/// out the AAC's priming
fn primed(dir: &Path) -> PathBuf {
    primed_with_keyframes(dir, "primed.mp4", 24)
}

/// `primed` with a keyframe every `keyint` frames, written into `dir` as
/// `name`. Each GOP after the first is open. Its keyframe comes before the
/// B-frames that show ahead of it
fn primed_with_keyframes(dir: &Path, name: &str, keyint: u32) -> PathBuf {
    let video = ["-f", "lavfi", "-i", "testsrc2=size=128x72:rate=24000/1001"];
    let audio = ["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=1"];
    let x265 = format!("log-level=error:keyint={keyint}:min-keyint={keyint}:bframes=3");
    let codecs = ["-frames:v", "24", "-c:v", "libx265", "-preset", "ultrafast"];
    let args = [
        &video[..],
        &audio,
        &codecs,
        &["-x265-params", &x265, "-c:a", "aac"],
    ]
    .concat();

    ffmpeg_to_file(dir, name, &args)
}

/// `file` copied by ffmpeg into `name` in `dir`, with `options`
fn copied_with_options(dir: &Path, file: &Path, name: &str, options: &[&str]) -> PathBuf {
    let file = file.to_string_lossy().into_owned();
    let args = [&["-i", &file, "-c", "copy"][..], options].concat();

    ffmpeg_to_file(dir, name, &args)
}

/// `file` cut half a second in by ffmpeg, without an encode, written into
/// `dir` as `name`. ffmpeg keeps the frames from the keyframe before the
/// cut. Each track's edit list starts its media at the cut
fn cut(dir: &Path, file: &Path, name: &str) -> PathBuf {
    let file = file.to_string_lossy().into_owned();

    ffmpeg_to_file(dir, name, &["-ss", "0.5", "-i", &file, "-c", "copy"])
}

/// `file`, an MP4 of `primed`, with its video's edit list starting the
/// media at 0, written into `dir`. The first shown frame is two frames
/// in. ffmpeg writes the video's `trak` first and the `moov` last, with an
/// `elst` of version 0
pub(super) fn video_edit_from_media_start(dir: &Path, file: &Path) -> PathBuf {
    let mut bytes = fs::read(file).unwrap();
    let mut moov = 0;
    while &bytes[moov + 4..moov + 8] != b"moov" {
        moov += u32::from_be_bytes(bytes[moov..moov + 4].try_into().unwrap()) as usize;
    }

    let elst = moov
        + (bytes[moov..].windows(4))
            .position(|kind| kind == b"elst")
            .unwrap();
    assert_eq!(bytes[elst + 4], 0, "an elst of version 0");
    // past the version and flags, the entry count and the first segment's
    // duration
    let media_time = elst + 16;
    bytes[media_time..media_time + 4].copy_from_slice(&0u32.to_be_bytes());
    let path = dir.join("from-media-start.mp4");
    fs::write(&path, bytes).unwrap();

    path
}

/// An HEVC track keyed 1 of 25 frames of 40 ms
fn hevc_track(edits: Option<Vec<Mp4Edit>>) -> Mp4Track {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[AMF_SPS]))]);
    let later = Mp4Sample {
        sync: false,
        ..Mp4Sample::new(&hevc_frame(&[TRAIL]), 40)
    };
    let mut samples = vec![Mp4Sample::new(&hevc_frame(&[IDR]), 40)];
    samples.extend(std::iter::repeat_n(later, 24));
    let mut video = Mp4Track::new(1, b"vide", entry, 1000, samples);
    (video.width, video.height) = (64, 48);
    video.edits = edits;

    video
}

/// An AAC track keyed `track_id` of 47 frames of 48 kHz stereo, with the
/// edit list of `edits`
fn aac_track(track_id: u32, edits: Vec<Mp4Edit>) -> Mp4Track {
    let entry = sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&[0x11, 0x90]))]);
    let frames = (0..47).map(|n| Mp4Sample::new(&[n; 8], 1024)).collect();
    let mut aac = Mp4Track::new(track_id, b"soun", entry, 48000, frames);
    aac.edits = Some(edits);

    aac
}

/// The edit list ffmpeg gives the AAC of `aac_track`: the frames after its
/// first 1024 samples, which are priming
fn priming_edit() -> Vec<Mp4Edit> {
    vec![Mp4Edit::new(981, 1024)]
}

/// The MP4 file of `tracks`, written into `dir` as `name`
fn built_mp4(dir: &Path, name: &str, tracks: Vec<Mp4Track>) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, Mp4File::new(tracks).bytes()).unwrap();

    path
}

/// The move the reader's clock gives the tracks of `file` keyed
/// `track_ids`, in nanoseconds
fn clock_move_nanos(file: &Path, track_ids: &[u32]) -> i64 {
    let bytes = fs::read(file).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    let kept = (movie.tracks.iter()).filter(|track| track_ids.contains(&track.header.track_id));
    let clocks: Vec<TrackClock> = kept
        .map(|track| {
            let entry = MatroskaEntry::read(&movie, track, &mut Cursor::new(&bytes)).unwrap();
            TrackClock::of(track, movie.timescale, entry.packing).unwrap()
        })
        .collect();

    Move::of(&clocks).nanos
}

/// The job that keeps the tracks `kept` of `probe`, the probe of `in.mp4`,
/// in `out.mkv`. It encodes the video among `encoded` with x265, and the
/// audio to FLAC
fn job_keeping(probe: &MediaInfo, kept: &[TrackRef], encoded: &[TrackRef]) -> RemuxSpec {
    let x265 = VideoEncode {
        preset: Some(Preset::X265(X265Preset::UltraFast)),
        ..x265_encode()
    };
    let flac = AudioEncode {
        codec: AudioCodec::Flac,
        bitrate_kbps: None,
        downmix: None,
    };
    let intents = |track: TrackRef| match probe.video(track.id) {
        Some(_) => Intents::Video(VideoIntents {
            encode: Some(x265),
            ..VideoIntents::default()
        }),
        None => Intents::Audio(AudioIntents {
            encode: Some(flac),
            sync: None,
        }),
    };

    let mut spec = RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv");
    spec.select_tracks(kept).unwrap();
    spec.transforms = (encoded.iter())
        .map(|&track| TrackTransform {
            track,
            intents: intents(track),
        })
        .collect();

    spec
}

/// Each value that follows `option` in the plan of `spec` on `probe`
fn plan_values(spec: &RemuxSpec, probe: &MediaInfo, option: &str) -> Vec<String> {
    let rendered = render(&compile(spec, &plan_context(probe), graph::anchor(spec)));
    let words: Vec<&str> = rendered.split_whitespace().collect();

    (words.windows(2))
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].to_owned())
        .collect()
}

/// The encode's `-output_ts_offset` in the plan of `spec` on `probe`
fn offsets(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    plan_values(spec, probe, "-output_ts_offset")
}

/// mkvmerge's `--sync` in the plan of `spec` on `probe`
fn syncs(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    plan_values(spec, probe, "--sync")
}

/// The filters of the video encode of each output of the plan of `spec` on
/// `probe`
fn video_filters(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    plan_values(spec, probe, "-filter:v:0")
}

/// The output of `spec` as its probe reads: the tracks `spec` keeps of
/// `probe`, in Matroska, each at its start in `starts`, in seconds. An
/// encoded track is of its encode's codec
fn output_of(spec: &RemuxSpec, probe: &MediaInfo, starts: &[f64]) -> MediaInfo {
    let mut output = probe.clone();
    output.container.format = Some("matroska,webm".to_owned());
    output.tracks = (spec.tracks.iter().zip(starts).zip(0..))
        .map(|((kept, &start), index)| {
            let is_kept = |track: &&probe::Track| {
                (track.common()).is_some_and(|common| u64::from(common.index) == kept.id)
            };
            let mut track = probe.tracks.iter().find(is_kept).unwrap().clone();
            let common = track.common_mut().unwrap();
            (common.index, common.start_secs) = (index, Some(start));
            if let Some(encode) = spec.transform(kept.track_ref()).and_then(Intents::encode) {
                common.codec = encode.probe_name().to_owned();
            }

            track
        })
        .collect();

    output
}

/// The start verify expects of each track of the output of `spec` on
/// `probe` that it finds starting elsewhere, by the track's place. The
/// output's tracks start at `starts`, in seconds
fn expected_starts(spec: &RemuxSpec, probe: &MediaInfo, starts: &[f64]) -> Vec<(usize, String)> {
    let output = output_of(spec, probe, starts);
    let found = remux::verify(spec, &plan_context(probe), &output, &[]);

    (found.into_iter())
        .filter(|divergence| divergence.field == "start")
        .map(|divergence| (divergence.track.unwrap(), divergence.expected))
        .collect()
}

/// The start verify expects of track `track`, alone
fn expected(track: usize, start: &str) -> Vec<(usize, String)> {
    vec![(track, start.to_owned())]
}

/// ffmpeg's default MP4 starts its AAC 1024 samples before 0, in an edit
/// list. ffprobe starts it at 0. mkvmerge moves every track it reads by
/// the AAC's start. A remux puts the video 21 ms in
#[test]
fn an_aac_primed_mp4_moves_by_its_audios_start_after_the_edit() {
    let no_values = Vec::<String>::new();
    let dir = tempfile::tempdir().unwrap();
    let file = primed(dir.path());
    let probe = kept_by_mkvmerge(&probed(&file));
    assert_eq!(probe.container.start_secs, Some(0.0));
    assert_eq!(clock_move_nanos(&file, &[1, 2]), PRIMING_NANOS);
    assert_eq!(clock_move_nanos(&file, &[1]), 0);

    // the encoded video lands where mkvmerge puts its copy
    let video_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    assert_eq!(offsets(&video_encoded, &probe), ["0.021333"]);
    assert_eq!(syncs(&video_encoded, &probe), no_values);
    assert_eq!(
        expected_starts(&video_encoded, &probe, &[10.0, 0.0]),
        expected(0, "0.021 s")
    );

    // mkvmerge reads the video alone and moves it by nothing. Its sync
    // puts it where the move of both tracks does
    let audio_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[AUDIO]);
    assert_eq!(offsets(&audio_encoded, &probe), ["0.021333"]);
    assert_eq!(syncs(&audio_encoded, &probe), ["0:21"]);

    // the audio alone moves by its own start
    let audio_alone = job_keeping(&probe, &[AUDIO], &[AUDIO]);
    assert_eq!(offsets(&audio_alone, &probe), ["0.021333"]);
    assert_eq!(
        expected_starts(&audio_alone, &probe, &[10.0]),
        expected(0, "0.021 s")
    );

    // the video alone does not move by the audio it leaves out
    let video_alone = job_keeping(&probe, &[VIDEO], &[VIDEO]);
    assert_eq!(offsets(&video_alone, &probe), no_values);
    assert_eq!(
        expected_starts(&video_alone, &probe, &[10.0]),
        expected(0, "0.000 s")
    );
}

/// Without an edit list, an HEVC track of B-frames starts at its first
/// shown frame, two frames in. The reader truncates that start to the
/// nanosecond. ffprobe gives it to the microsecond
#[test]
fn an_mp4_of_b_frames_without_edit_lists_moves_by_its_first_shown_frame() {
    let no_values = Vec::<String>::new();
    let dir = tempfile::tempdir().unwrap();
    let options = ["-use_editlist", "0"];
    let file = copied_with_options(dir.path(), &primed(dir.path()), "plain.mp4", &options);
    let probe = kept_by_mkvmerge(&probed(&file));
    assert_eq!(probe.video(0).unwrap().common.start_secs, Some(0.083417));
    assert_eq!(clock_move_nanos(&file, &[1]), -83_416_666);
    assert_eq!(clock_move_nanos(&file, &[1, 2]), 0);

    // the video alone is the mux's, which feeds it as the reader reads it
    // and moves it to 0. No offset moves the encode
    let video_alone = job_keeping(&probe, &[VIDEO], &[VIDEO]);
    assert_eq!(offsets(&video_alone, &probe), no_values);
    assert_eq!(syncs(&video_alone, &probe), no_values);
    assert_eq!(
        expected_starts(&video_alone, &probe, &[10.0]),
        expected(0, "0.000 s")
    );

    // beside the audio, which starts at 0, it keeps its start
    let video_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    assert_eq!(offsets(&video_encoded, &probe), no_values);
    assert_eq!(
        expected_starts(&video_encoded, &probe, &[10.0, 0.0]),
        expected(0, "0.083 s")
    );

    // mkvmerge reads the video alone and moves it to 0. Its sync puts it
    // back
    let audio_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[AUDIO]);
    assert_eq!(offsets(&audio_encoded, &probe), no_values);
    assert_eq!(syncs(&audio_encoded, &probe), ["0:83"]);
}

/// An empty edit of 500 ms delays the video, and ffprobe starts it at
/// 0.5 s. The AAC beside it starts 1024 samples before 0
#[test]
fn an_mp4_whose_video_follows_an_empty_edit_moves_by_its_primed_audio() {
    let dir = tempfile::tempdir().unwrap();
    let delayed = [Mp4Edit::new(500, -1), Mp4Edit::new(1000, 0)];
    let tracks = vec![
        hevc_track(Some(delayed.to_vec())),
        aac_track(2, priming_edit()),
    ];
    let file = built_mp4(dir.path(), "delayed.mp4", tracks);
    let probe = kept_by_mkvmerge(&probed(&file));
    assert_eq!(probe.video(0).unwrap().common.start_secs, Some(0.5));
    assert_eq!(clock_move_nanos(&file, &[1, 2]), PRIMING_NANOS);
    assert_eq!(clock_move_nanos(&file, &[1]), -500_000_000);

    let video_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    assert_eq!(offsets(&video_encoded, &probe), ["0.021333"]);
    assert_eq!(
        expected_starts(&video_encoded, &probe, &[10.0, 0.0]),
        expected(0, "0.521 s")
    );

    // the video alone is the mux's, which needs no offset
    let video_alone = job_keeping(&probe, &[VIDEO], &[VIDEO]);
    assert_eq!(offsets(&video_alone, &probe), Vec::<String>::new());
    assert_eq!(
        expected_starts(&video_alone, &probe, &[10.0]),
        expected(0, "0.000 s")
    );
}

/// A lossless cut keeps the picture and the sound from half a second
/// before the cut. The reader starts them there, and mkvmerge shows them.
/// ffprobe starts both at the cut. The FLAC of the AAC starts at the cut
/// too. Verify measures it from where mkvmerge puts the copied picture
#[test]
fn an_audio_encode_beside_the_copied_video_of_a_cut_is_placed_by_mkvmerges_copy() {
    let clean = Vec::<(usize, String)>::new();
    let dir = tempfile::tempdir().unwrap();
    let file = cut(dir.path(), &primed(dir.path()), "cut.mp4");
    let probe = kept_by_mkvmerge(&probed(&file));
    let video = probe.video(0).unwrap().common.mp4.unwrap();
    assert_eq!(video.first_block_nanos, Some(-500_000_000));
    assert_eq!(probe.video(0).unwrap().common.start_secs, Some(0.0));
    let moved = clock_move_nanos(&file, &[1, 2]);
    assert_eq!(moved, 500_000_000 + PRIMING_NANOS);

    let audio_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[AUDIO]);
    assert_eq!(offsets(&audio_encoded, &probe), ["0.521333"]);
    assert_eq!(syncs(&audio_encoded, &probe), ["0:21"]);
    assert_eq!(
        expected_starts(&audio_encoded, &probe, &[0.021, 0.521]),
        clean
    );
    // the sound beside the first frame mkvmerge keeps is half a second
    // early
    assert_eq!(
        expected_starts(&audio_encoded, &probe, &[0.021, 0.021]),
        expected(1, "0.500 s")
    );

    // a cut of open GOPs keeps a keyframe half a millisecond after the cut,
    // then the B-frames that show before it. The probe starts mkvmerge's
    // copy at that keyframe, its first block
    let open_gops = primed_with_keyframes(dir.path(), "open-gops.mp4", 12);
    let file = cut(dir.path(), &open_gops, "open-gops-cut.mp4");
    let probe = kept_by_mkvmerge(&probed(&file));
    let video = probe.video(0).unwrap().common.mp4.unwrap();
    assert_eq!(video.start_nanos, Some(-124_625_000));
    assert_eq!(video.first_block_nanos, Some(500_000));
    let audio_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[AUDIO]);
    assert_eq!(offsets(&audio_encoded, &probe), ["0.222667"]);
    assert_eq!(syncs(&audio_encoded, &probe), ["0:98"]);
    assert_eq!(
        expected_starts(&audio_encoded, &probe, &[0.223, 0.223]),
        clean
    );
}

/// The video's edit list starts its media at 0, two frames before its
/// first shown frame. mkvmerge starts the video there, 83 ms in, beside the
/// primed AAC. ffprobe starts it at 0, and so does ffmpeg's read of it. A
/// filter of the encode moves its frames to where mkvmerge shows its copy.
///
/// Kept alone, the video moves to 0. Its frames would then lie 83 ms before
/// 0 without the filter. ffmpeg's Matroska muxer would move them, and every
/// other track of the scratch file, to 0. An encode written by ffmpeg into
/// a file of its own keeps ffmpeg's times
#[test]
fn a_video_edited_from_its_media_start_is_placed_as_mkvmerge_times_it() {
    let no_values = Vec::<String>::new();
    let dir = tempfile::tempdir().unwrap();
    let file = video_edit_from_media_start(dir.path(), &primed(dir.path()));
    let probe = kept_by_mkvmerge(&probed(&file));
    let video = probe.video(0).unwrap().common.mp4.unwrap();
    let shift_nanos = 83_416_666;
    assert_eq!(video.start_nanos, Some(shift_nanos));
    assert_eq!(probe.video(0).unwrap().common.start_secs, Some(0.0));
    assert_eq!(clock_move_nanos(&file, &[1, 2]), PRIMING_NANOS);
    let shifted = [format!("setpts=PTS+round(0.{shift_nanos:09}/TB)")];

    // the encode's frames are 83 ms early, and its filter moves them back
    let video_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    assert_eq!(offsets(&video_encoded, &probe), ["0.021333"]);
    assert_eq!(video_filters(&video_encoded, &probe), shifted);
    assert_eq!(syncs(&video_encoded, &probe), no_values);
    let clean = Vec::<(usize, String)>::new();
    assert_eq!(
        expected_starts(&video_encoded, &probe, &[0.104, 0.0]),
        clean
    );
    assert_eq!(
        expected_starts(&video_encoded, &probe, &[0.021, 0.0]),
        expected(0, "0.105 s")
    );

    // mkvmerge reads the video alone and moves it to 0. Its sync puts it
    // 105 ms in, where the FLAC's 21 ms are measured from
    let audio_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[AUDIO]);
    assert_eq!(offsets(&audio_encoded, &probe), ["0.021333"]);
    assert_eq!(syncs(&audio_encoded, &probe), ["0:105"]);
    assert_eq!(
        expected_starts(&audio_encoded, &probe, &[0.105, 0.021]),
        clean
    );

    // the video alone is the mux's, which feeds it as the reader reads
    // it. No offset and no filter move the encode
    let video_alone = job_keeping(&probe, &[VIDEO], &[VIDEO]);
    assert_eq!(offsets(&video_alone, &probe), no_values);
    assert_eq!(video_filters(&video_alone, &probe), no_values);
    assert_eq!(syncs(&video_alone, &probe), no_values);
    assert_eq!(
        expected_starts(&video_alone, &probe, &[10.0]),
        expected(0, "0.000 s")
    );

    let mut extracted = job_keeping(&probe, &[AUDIO], &[VIDEO]);
    extracted.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
    assert_eq!(video_filters(&extracted, &probe), no_values);
}

/// The video edited from its media start, encoded beside its sound. The
/// mux feeds it to its encode as the reader reads it, 83 ms after the
/// edit, and moves it with the sound by the AAC's priming. No filter and
/// no offset move the encode. On mkvmerge's route ffmpeg's encode starts
/// the video at its first frame, and the filter moves it back. Verify
/// expects the encode where mkvmerge puts the plain remux of the video,
/// 105 ms in, on each route
#[test]
fn an_encoded_mp4_picture_is_expected_where_its_plain_remux_starts_on_each_route() {
    let no_values = Vec::<String>::new();
    let clean = Vec::<(usize, String)>::new();
    let dir = tempfile::tempdir().unwrap();
    let file = video_edit_from_media_start(dir.path(), &primed(dir.path()));
    let probe = probed(&file);
    let shift_nanos = 83_416_666;
    let shifted = [format!("setpts=PTS+round(0.{shift_nanos:09}/TB)")];

    let muxed = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    assert!(fed_by_the_mux(&muxed, from_ref(&probe), VIDEO));
    assert_eq!(video_filters(&muxed, &probe), no_values);
    assert_eq!(offsets(&muxed, &probe), no_values);
    assert_eq!(expected_starts(&muxed, &probe, &[0.105, 0.0]), clean);
    assert_eq!(
        expected_starts(&muxed, &probe, &[0.021, 0.0]),
        expected(0, "0.105 s")
    );

    let kept = kept_by_mkvmerge(&probe);
    let by_mkvmerge = job_keeping(&kept, &[VIDEO, AUDIO], &[VIDEO]);
    assert!(!fed_by_the_mux(&by_mkvmerge, from_ref(&kept), VIDEO));
    assert_eq!(video_filters(&by_mkvmerge, &kept), shifted);
    assert_eq!(expected_starts(&by_mkvmerge, &kept, &[0.105, 0.0]), clean);
    assert_eq!(
        expected_starts(&by_mkvmerge, &kept, &[0.021, 0.0]),
        expected(0, "0.105 s")
    );
}

/// A cut video whose GPU encode a pass reads, and that the output does not
/// keep, has a scratch file of its own. Its offset starts the encode's
/// first frame at 0. The reader starts the video 333 ms before 0. ffmpeg
/// leaves out the frames ahead of the edit, and starts the encode at
/// ffprobe's start of the video, 0
#[test]
fn the_unkept_encode_of_a_cut_video_starts_at_ffmpegs_first_frame() {
    let mut cut = hdr10(0);
    if let probe::Track::Video(video) = &mut cut {
        video.hdr10 = Some(P3_1000_PROBED);
    }
    let mut probe = mp4_of(vec![cut, audio(1)], &[-333_333_333, 0]);
    for track in &mut probe.tracks {
        track.common_mut().unwrap().start_secs = Some(0.0);
    }
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    spec.select_tracks(&[AUDIO]).unwrap();
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(nvenc_encode()),
            ..VideoIntents::default()
        }),
    }];
    spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];

    let patches = picked_steps(&spec, &probe, |step| {
        matches!(step, Step::PatchGpuStream(_)).then_some(())
    });
    assert_eq!(patches.len(), 1, "a pass reads the encode");
    assert_eq!(offsets(&spec, &probe), Vec::<String>::new());
}

/// A track the reader does not time takes no part in the move of its
/// file. The output writes no such track: validate refuses a job that
/// keeps one. The move of the tracks the reader times starts the earliest
/// of them at 0
#[test]
fn a_track_the_reader_does_not_time_takes_no_part_in_the_move() {
    let no_values = Vec::<String>::new();
    let dir = tempfile::tempdir().unwrap();
    let two_edits = vec![Mp4Edit::new(500, 0), Mp4Edit::new(481, 24576)];
    let tracks = vec![
        hevc_track(None),
        aac_track(2, priming_edit()),
        aac_track(3, two_edits),
    ];
    let file = built_mp4(dir.path(), "edited.mp4", tracks);
    let probe = kept_by_mkvmerge(&probed(&file));
    let untimed = probe.audio(2).unwrap().common.mp4.unwrap();
    assert!(!untimed.timed);
    let ffprobe_starts = (probe.selectable()).map(|(_, c)| c.start_secs);
    assert!(
        ffprobe_starts.eq([Some(0.0); 3]),
        "ffprobe starts each at 0"
    );

    // the reader starts the primed AAC 21 ms before 0, and the move starts
    // it at 0, with the untimed track and without it
    let all = job_keeping(&probe, &[VIDEO, AUDIO, TrackRef::input(2)], &[VIDEO]);
    assert_eq!(offsets(&all, &probe), ["0.021333"]);
    assert_eq!(
        expected_starts(&all, &probe, &[10.0, 0.0, 0.0]),
        expected(0, "0.021 s")
    );
    let timed = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    assert_eq!(offsets(&timed, &probe), ["0.021333"]);

    // the video starts at 0, and nothing moves
    let unprimed = job_keeping(&probe, &[VIDEO, TrackRef::input(2)], &[VIDEO]);
    assert_eq!(offsets(&unprimed, &probe), no_values);
}

/// ffmpeg's fragmented MP4 has no edit list, and the plan of a job that
/// mkvmerge writes reads none of what the reader says of it. ffprobe
/// starts its video two frames in
#[test]
fn a_file_the_reader_does_not_read_moves_by_ffprobes_starts() {
    let no_values = Vec::<String>::new();
    let dir = tempfile::tempdir().unwrap();
    let options = ["-movflags", "frag_keyframe+empty_moov"];
    let file = copied_with_options(dir.path(), &primed(dir.path()), "frag.mp4", &options);
    let probe = kept_by_mkvmerge(&probed(&file));
    // the plan reads none of the reader's facts of a fragmented file
    assert!(probe.container.mp4_fragmented);
    assert!(probe.selectable().all(|(_, common)| common.mp4.is_none()));

    // the video alone is the mux's, which reads a fragmented file and
    // needs no offset
    let video_alone = job_keeping(&probe, &[VIDEO], &[VIDEO]);
    assert_eq!(offsets(&video_alone, &probe), no_values);
    let video_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    assert_eq!(offsets(&video_encoded, &probe), no_values);
}

/// The output leaves out a CEA-608 track, whose handler is `clcp`, and it
/// takes no part in the move. It writes timed text under a `subt` handler,
/// which counts. Each such track starts at 0 here, before the video's empty
/// edit ends
#[test]
fn a_track_the_output_leaves_out_takes_no_part_in_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let cues = || {
        let cue = timed_text_sample("One", &[]);
        vec![Mp4Sample::new(&cue, 500), Mp4Sample::new(&cue, 500)]
    };
    let captions = Mp4Track::new(2, b"clcp", sample_entry(b"c608", &[], &[]), 1000, cues());
    let text = Mp4Track::new(3, b"subt", timed_text_entry(), 1000, cues());
    let delayed = vec![Mp4Edit::new(500, -1), Mp4Edit::new(1000, 0)];
    let tracks = vec![hevc_track(Some(delayed)), captions, text];
    let file = built_mp4(dir.path(), "captions.mp4", tracks);
    let probe = probed(&file);
    let uncarried: Vec<Option<Uncarried>> = (probe.selectable())
        .map(|(_, common)| common.mp4.unwrap().uncarried)
        .collect();
    let clcp = Uncarried::Handler(b"clcp".into());
    assert_eq!(uncarried, [None, Some(clcp), None]);
    let ffprobe_starts = (probe.selectable()).map(|(_, c)| c.start_secs);
    assert!(ffprobe_starts.eq([Some(0.5), Some(0.0), Some(0.0)]));

    let moved = |kept: &[TrackRef]| {
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
        spec.select_tracks(kept).unwrap();
        output_move_nanos(&spec, from_ref(&probe), 0)
    };
    assert_eq!(moved(&[VIDEO, TrackRef::input(1)]), -500_000_000);
    let with_text = [VIDEO, TrackRef::input(1), TrackRef::input(2)];
    assert_eq!(moved(&with_text), 0);
}

/// mkvmerge keeps a Matroska file's times. The encode puts its scratch
/// back at the file's start. The carry pairs frames from there, for a
/// start below 0 too
#[test]
fn a_matroska_source_keeps_its_start_in_the_encode_and_the_carry() {
    let mut probe = kept_by_mkvmerge(&film());
    let carry_start = |probe: &MediaInfo| {
        let spec = with_the_audio_synced(encoding(probe, x265_encode()));
        let graph = compile(&spec, &plan_context(probe), graph::anchor(&spec));
        let order = graph.order().unwrap();
        let carry = order.iter().find_map(|&node| match &graph[node].step {
            Step::Carry(carry) => Some(carry.file_start),
            _ => None,
        });
        (offsets(&spec, probe), carry.expect("a carry"))
    };

    probe.container.start_secs = Some(0.977);
    assert_eq!(carry_start(&probe), (vec!["0.977".to_owned()], 977_000_000));

    // an Opus track's codec delay starts a file below 0
    probe.container.start_secs = Some(-0.0065);
    assert_eq!(
        carry_start(&probe),
        (vec!["-0.0065".to_owned()], -6_500_000)
    );
}

/// The start of each track of `file`, in seconds
async fn starts_of(tools: &Tools, file: &Path) -> Vec<Option<f64>> {
    let info = probe::probe_with(tools, file).await.unwrap();

    info.selectable()
        .map(|(_, common)| common.start_secs)
        .collect()
}

/// The start of each track of `output`, which the job of `spec` writes of
/// `source` with `tools`, in seconds. Asserts that the job verifies clean
async fn starts_of_run(
    tools: &Tools,
    mut spec: RemuxSpec,
    source: &Path,
    output: &Path,
) -> Vec<Option<f64>> {
    spec.input = source.to_owned();
    spec.destination = Destination::new_file(output);
    run_clean(tools, &spec).await;

    starts_of(tools, output).await
}

/// The start of each track of mkvmerge's Matroska of `source`, written
/// into `dir`, in seconds
async fn starts_of_mkvmerge_remux(tools: &Tools, source: &Path, dir: &Path) -> Vec<Option<f64>> {
    let remuxed = dir.join("remuxed.mkv");
    let text = |path: &Path| path.to_string_lossy().into_owned();
    run_mkvmerge(
        &tools.mkvmerge,
        &["-q", "-o", &text(&remuxed), &text(source)],
    );

    starts_of(tools, &remuxed).await
}

/// Runs with MKVToolNix in tools/. mkvmerge's Matroska of ffmpeg's default
/// MP4 starts the video 21 ms after the AAC. The encode of the video, as
/// the plan runs it, lands at the same place beside the AAC's copy
#[tokio::test]
async fn an_encode_of_an_aac_primed_mp4_lands_where_mkvmerge_puts_its_video() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let source = primed(dir.path());
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let spec = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    let starts = [Some(0.021), Some(0.0)];
    let output = dir.path().join("out.mkv");
    assert_eq!(starts_of_run(&tools, spec, &source, &output).await, starts);
    assert_eq!(
        starts_of_mkvmerge_remux(&tools, &source, dir.path()).await,
        starts
    );
}

/// Runs with MKVToolNix in tools/. The mux feeds the AAC of a cut as the
/// reader reads it, from half a second before the cut, so its FLAC starts
/// where mkvmerge's copy of the AAC starts. The first frame mkvmerge keeps
/// of the video is half a second before the cut, or after it in a cut of
/// open GOPs. The job verifies clean
#[tokio::test]
async fn an_audio_encode_beside_the_copied_video_of_a_cut_starts_where_its_copy_starts() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let open_gops = primed_with_keyframes(dir.path(), "open-gops.mp4", 12);
    let cuts = [
        ("cut", primed(dir.path()), Some(0.021)),
        ("open-gops-cut", open_gops, Some(0.223)),
    ];
    for (name, source, starts) in cuts {
        let source = cut(dir.path(), &source, &format!("{name}.mp4"));
        let probe = probe::probe_with(&tools, &source).await.unwrap();
        let spec = job_keeping(&probe, &[VIDEO, AUDIO], &[AUDIO]);
        let output = dir.path().join(format!("{name}.mkv"));
        let output = starts_of_run(&tools, spec, &source, &output).await;
        assert_eq!(output[0], starts, "{name}");
        let remuxed = starts_of_mkvmerge_remux(&tools, &source, dir.path()).await;
        assert_eq!(output, remuxed, "{name}: the copies' starts");
    }
}

/// Runs with MKVToolNix in tools/. The video's edit list starts its media
/// two frames before its first shown frame. The encode of the video lands
/// where mkvmerge shows its copy. The FLAC of the AAC beside the copied
/// video holds the AAC's priming, as the mux feeds it, and starts where
/// mkvmerge's copy of the AAC starts. Each job verifies clean
#[tokio::test]
async fn a_video_edited_from_its_media_start_is_encoded_where_mkvmerge_puts_it() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let source = video_edit_from_media_start(dir.path(), &primed(dir.path()));
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let remuxed = starts_of_mkvmerge_remux(&tools, &source, dir.path()).await;
    assert_eq!(remuxed, [Some(0.105), Some(0.0)]);

    let video_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO]);
    let output = dir.path().join("video-encoded.mkv");
    let output = starts_of_run(&tools, video_encoded, &source, &output).await;
    let apart = (output[0].unwrap() - remuxed[0].unwrap()).abs();
    assert!(apart < 0.0015, "{output:?} against {remuxed:?}");
    assert_eq!(output[1], remuxed[1], "the copied AAC");

    let audio_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[AUDIO]);
    let output = dir.path().join("audio-encoded.mkv");
    let output = starts_of_run(&tools, audio_encoded, &source, &output).await;
    assert_eq!(output, remuxed);
}

/// Runs with MKVToolNix in tools/. The video's edit list starts its media
/// two frames before its first shown frame, and the job's move starts the
/// video at 0. Its encode lands at 0, where mkvmerge puts its copy of the
/// video kept alone. The AAC behind an empty edit of 200 ms starts after
/// the video. The FLAC of it keeps its place beside the video. Each job
/// verifies clean
#[tokio::test]
async fn a_video_edited_from_its_media_start_and_moved_to_0_is_encoded_at_0() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let source = video_edit_from_media_start(dir.path(), &primed(dir.path()));
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let copied = job_keeping(&probe, &[VIDEO], &[]);
    let output = dir.path().join("copied.mkv");
    assert_eq!(
        starts_of_run(&tools, copied, &source, &output).await,
        [Some(0.0)]
    );
    let encoded = job_keeping(&probe, &[VIDEO], &[VIDEO]);
    let output = dir.path().join("encoded.mkv");
    assert_eq!(
        starts_of_run(&tools, encoded, &source, &output).await,
        [Some(0.0)]
    );

    let bytes = fs::read(&source).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    let EditList::Media(edit) = movie.tracks[1].edits else {
        panic!("one media edit: {:?}", movie.tracks[1].edits)
    };
    let duration = u32::try_from(edit.segment_duration).unwrap();
    let media_time = i32::try_from(edit.media_time).unwrap();
    let delayed = dir.path().join("audio-delayed.mp4");
    let edits = [(200, -1), (duration, media_time)];
    fs::write(&delayed, with_track_edits(&bytes, 1, &edits)).unwrap();
    let probe = probe::probe_with(&tools, &delayed).await.unwrap();
    assert_eq!(probe.container.start_secs, Some(0.0));
    let both_encoded = job_keeping(&probe, &[VIDEO, AUDIO], &[VIDEO, AUDIO]);
    let output = dir.path().join("both-encoded.mkv");
    let starts = starts_of_run(&tools, both_encoded, &delayed, &output).await;
    assert_eq!(starts, [Some(0.0), Some(0.117)]);
}

/// A video whose edit list the reader does not time, from 0, sound behind
/// an empty edit of 500 ms and cues behind one of 1 s. The cues' extraction
/// in a job that writes no new file lines up with the file as ffprobe
/// reads it: the video starts it at 0, and the cues start at 1 s. The job
/// says so. A remux refuses the video, and moves the sound and the cues by
/// the reader's starts. So does a job of no new file whose kept tracks the
/// reader all times
#[test]
fn a_job_of_no_new_file_moves_by_ffprobes_starts_where_the_reader_does_not_time_a_track() {
    let dir = tempfile::tempdir().unwrap();
    let cues = || {
        let cue = timed_text_sample("One", &[]);
        vec![Mp4Sample::new(&cue, 500), Mp4Sample::new(&cue, 500)]
    };
    let file_of = |name: &str, video_edits: Vec<Mp4Edit>| {
        let mut text = Mp4Track::new(3, b"subt", timed_text_entry(), 1000, cues());
        text.edits = Some(vec![Mp4Edit::new(1000, -1), Mp4Edit::new(1000, 0)]);
        let sound = aac_track(2, vec![Mp4Edit::new(500, -1), Mp4Edit::new(981, 0)]);
        let tracks = vec![hevc_track(Some(video_edits)), sound, text];
        probed(&built_mp4(dir.path(), name, tracks))
    };
    // the video plays 200 ms, and again from 400 ms in
    let untimed = file_of(
        "untimed.mp4",
        vec![Mp4Edit::new(200, 0), Mp4Edit::new(200, 400)],
    );
    let timed = file_of("timed.mp4", vec![Mp4Edit::new(1000, 0)]);
    let video_facts = |probe: &MediaInfo| probe.video(0).unwrap().common.mp4.unwrap();
    assert!(!video_facts(&untimed).timed);
    assert!(video_facts(&timed).timed);
    let text = TrackRef::input(2);
    let moved_by_ffprobe = |probe: &MediaInfo, spec: &RemuxSpec| {
        let found = warnings(spec, &plan_context(probe));
        let moved = |w: &Warning| matches!(w, Warning::Mp4ExtractionMovedByFfprobe { track, .. } if *track == text);
        found.iter().any(moved)
    };
    let extracting = |probe: &MediaInfo, destination| {
        let mut spec = RemuxSpec::keeping_all_to(probe, "in.mp4", destination);
        spec.extracts = vec![Extraction::track(text, "in.srt")];
        spec
    };

    let alone = extracting(&untimed, Destination::Untouched);
    assert_eq!(output_move_nanos(&alone, from_ref(&untimed), 0), 0);
    assert!(moved_by_ffprobe(&untimed, &alone));
    let words = Warning::Mp4ExtractionMovedByFfprobe {
        track: text,
        kind: TrackKind::Subtitle,
    };
    assert_eq!(
        words.detail(),
        "is extracted with times moved by ffprobe's starts, which can differ from a remux's: remuxkit's MP4 reader does not time every track of the file"
    );

    let mut remux = extracting(&untimed, Destination::new_file("out.mkv"));
    remux.select_tracks(&[AUDIO, text]).unwrap();
    assert_eq!(
        output_move_nanos(&remux, from_ref(&untimed), 0),
        -500_000_000
    );
    assert!(!moved_by_ffprobe(&untimed, &remux));

    let timed_alone = extracting(&timed, Destination::Untouched);
    assert_eq!(output_move_nanos(&timed_alone, from_ref(&timed), 0), 0);
    assert!(!moved_by_ffprobe(&timed, &timed_alone));
}

/// The facts of a fragmented file are the reader's too. A track the
/// output leaves out takes no part in the move there either: TTML that
/// ffprobe starts ahead of the video
#[test]
fn a_track_the_output_leaves_out_of_a_fragmented_file_takes_no_part_in_the_move() {
    let mut probe = mp4_of(vec![hdr10(0), subtitle(1)], &[0, 0]);
    probe.container.mp4_fragmented = true;
    let ttml = Mp4Facts {
        uncarried: Some(Uncarried::Ttml),
        ..Mp4Facts::refused(Mp4Refusal::Entry(EntryRefusal::Ttml))
    };
    for (common, start, facts) in [(0, 1.0, None), (1, 0.5, Some(ttml))] {
        let common = probe.tracks[common].common_mut().unwrap();
        let facts = facts.or(common.mp4).unwrap();
        common.start_secs = Some(start);
        common.fragmented = Some(FragmentedTrack {
            track_id: common.number.unwrap() as u32,
            codec_id: None,
            facts,
        });
        common.mp4 = None;
    }
    let spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");

    assert_eq!(
        output_move_nanos(&spec, from_ref(&probe), 0),
        -1_000_000_000
    );
}
