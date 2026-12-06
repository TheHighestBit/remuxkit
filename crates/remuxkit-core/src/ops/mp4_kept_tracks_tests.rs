//! What a remux into a new Matroska file does with each kind of kept track
//! of an MP4 file: it writes a track remuxkit's MP4 reader serves, under
//! the reader's own entry. It leaves out, with a warning, a track the
//! reader gives no block of and a track of a kind Matroska does not carry.
//! It refuses, before it starts, a job that keeps any other track the
//! reader does not serve, or that reads a file the reader reads nothing of

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use matroska_demuxer::{Frame, MatroskaFile};

use super::tests::run_clean;
use crate::changes::{Change, changes};
use crate::dovi::AMF_SPS;
use crate::mp4::{EditRefusal, EntryRefusal, FourCc, Refusal};
use crate::ops::{FileRefusal, TrackRefusal};
use crate::plan::PlanContext;
use crate::probe::{self, LeftOut, MediaInfo, Mp4Refusal, TrackKind, Uncarried};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Edit, Intents, RemuxSpec, SpecError, TrackRef,
    TrackSelection, TrackTransform,
};
use crate::testing::{
    Mp4Edit, Mp4File, Mp4Sample, Mp4Track, dev_tools, dolby_vision_box, esds, ffmpeg_to_file,
    hevc_frame, hvcc, mp4_box, mp4_full_box, plan_context, sample_entry, sound_entry,
    timed_text_entry, timed_text_sample, tone_inputs, visual_entry,
};
use crate::tools::Tools;
use crate::warnings::{Warning, warnings};

/// An HEVC IDR slice of a picture of 64 by 48
const IDR: &[u8] = &[0x26, 0x01, 0xAF, 0x10];

/// What a Matroska file holds of one track: its CodecID, its CodecPrivate
/// and each block's frame
#[derive(Debug, PartialEq)]
struct WrittenTrack {
    codec_id: String,
    codec_private: Option<Vec<u8>>,
    frames: Vec<Vec<u8>>,
}

/// Each track of the Matroska file `file`, in the order of its entries
fn written_tracks(file: &Path) -> Vec<WrittenTrack> {
    let mut demuxer = MatroskaFile::open(BufReader::new(File::open(file).unwrap())).unwrap();
    let numbers: Vec<u64> = (demuxer.tracks().iter())
        .map(|track| track.track_number().get())
        .collect();
    let mut tracks: Vec<WrittenTrack> = (demuxer.tracks().iter())
        .map(|track| WrittenTrack {
            codec_id: track.codec_id().to_owned(),
            codec_private: track.codec_private().map(<[u8]>::to_vec),
            frames: Vec::new(),
        })
        .collect();
    let mut frame = Frame::default();
    while demuxer.next_frame(&mut frame).unwrap() {
        let place = numbers.iter().position(|number| *number == frame.track);
        tracks[place.unwrap()].frames.push(frame.data.clone());
    }

    tracks
}

/// The probe of `path`
async fn probed(tools: &Tools, path: &Path) -> MediaInfo {
    probe::probe_with(tools, path).await.unwrap()
}

/// Runs the job that keeps every track of `input` into `out.mkv` beside
/// it, and asserts that it verifies clean. Returns the output's path, and
/// the job's warnings
async fn remuxed(tools: &Tools, input: &Path) -> (PathBuf, Vec<Warning>) {
    let output = input.with_file_name("out.mkv");
    let source = probed(tools, input).await;
    let spec = RemuxSpec::keeping_all(&source, input, &output);
    let warned = warnings(&spec, &plan_context(&source));
    run_clean(tools, &spec).await;

    (output, warned)
}

/// ffmpeg's decode of the first audio track of `file` into raw samples of
/// `format`, a raw format of ffmpeg such as `s24le`
fn decoded(file: &Path, format: &str) -> Vec<u8> {
    let dir = file.with_extension("decoded");
    std::fs::create_dir_all(&dir).unwrap();
    let input = file.to_string_lossy().into_owned();
    let codec = format!("pcm_{format}");
    let args = ["-i", &input, "-map", "0:a:0", "-c:a", &codec, "-f", format];
    let out = ffmpeg_to_file(&dir, &format!("samples.{format}"), &args);

    std::fs::read(out).unwrap()
}

/// TrueHD, and PCM of each sample entry the reader takes, come out under
/// the CodecID of the codec: big-endian PCM turned little-endian, and the
/// sign bit of signed 8-bit PCM flipped, as Matroska's 8-bit PCM is
/// unsigned. Each decodes as its source does, compared in the sample
/// format of its own codec
#[tokio::test]
async fn truehd_and_pcm_are_written_under_their_own_codec_ids_and_decode_as_their_source() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    // the file, its codec, its rate, its CodecID and the raw format its
    // samples decode to
    let cases = [
        ("truehd.mp4", "truehd", 48000, "A_TRUEHD", "s32le"),
        ("ipcm-le.mp4", "pcm_s16le", 48000, "A_PCM/INT/LIT", "s16le"),
        ("ipcm-be.mp4", "pcm_s16be", 48000, "A_PCM/INT/LIT", "s16le"),
        ("ipcm-32.mp4", "pcm_s32le", 48000, "A_PCM/INT/LIT", "s32le"),
        (
            "fpcm-32.mp4",
            "pcm_f32le",
            48000,
            "A_PCM/FLOAT/IEEE",
            "f32le",
        ),
        (
            "fpcm-64.mp4",
            "pcm_f64be",
            48000,
            "A_PCM/FLOAT/IEEE",
            "f64le",
        ),
        ("sowt.mov", "pcm_s16le", 48000, "A_PCM/INT/LIT", "s16le"),
        ("twos.mov", "pcm_s16be", 48000, "A_PCM/INT/LIT", "s16le"),
        ("s8.mov", "pcm_s8", 48000, "A_PCM/INT/LIT", "u8"),
        ("raw.mov", "pcm_u8", 48000, "A_PCM/INT/LIT", "u8"),
        ("in24.mov", "pcm_s24be", 48000, "A_PCM/INT/LIT", "s24le"),
        ("in32.mov", "pcm_s32be", 48000, "A_PCM/INT/LIT", "s32le"),
        ("fl32.mov", "pcm_f32be", 48000, "A_PCM/FLOAT/IEEE", "f32le"),
        ("fl64.mov", "pcm_f64be", 48000, "A_PCM/FLOAT/IEEE", "f64le"),
        // QuickTime's sound entry of version 2, for a rate past 16 bits
        ("lpcm.mov", "pcm_s24le", 96000, "A_PCM/INT/LIT", "s24le"),
    ];
    for (name, codec, rate, codec_id, format) in cases {
        let case = dir.path().join(name);
        std::fs::create_dir(&case).unwrap();
        let tone = tone_inputs(1, rate, "stereo");
        let codec_options = ["-c:a", codec, "-strict", "experimental"];
        let args: Vec<&str> = (tone.iter().map(String::as_str))
            .chain(codec_options)
            .collect();
        let input = ffmpeg_to_file(&case, name, &args);

        let (output, warned) = remuxed(&tools, &input).await;
        assert_eq!(warned, [], "{name}");
        let [written] = &written_tracks(&output)[..] else {
            panic!("{name}: one track");
        };
        assert_eq!(written.codec_id, codec_id, "{name}");
        let source = decoded(&input, format);
        assert!(!source.is_empty(), "{name}");
        assert!(decoded(&output, format) == source, "{name}: the sound");
    }
}

/// An MP4 file of three frames of HEVC under the track_ID 1, and of
/// `tracks` after it
fn with_video(tracks: Vec<Mp4Track>) -> Mp4File {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[AMF_SPS]))]);
    let samples = (0..3).map(|n| Mp4Sample {
        sync: n == 0,
        ..Mp4Sample::new(&hevc_frame(&[IDR]), 40)
    });
    let mut video = Mp4Track::new(1, b"vide", entry, 1000, samples.collect());
    (video.width, video.height) = (64, 48);

    Mp4File::new([vec![video], tracks].concat())
}

/// Writes `file` as `in.mp4` into `dir`. Returns its path
fn written(dir: &Path, file: &Mp4File) -> PathBuf {
    let path = dir.join("in.mp4");
    std::fs::write(&path, file.bytes()).unwrap();

    path
}

/// Dolby Vision AVC, under a `dvav` entry with its `dvcC`, comes out as
/// AVC: under the CodecID of AVC, with the `avcC` as its CodecPrivate, and
/// with its samples as its blocks
#[tokio::test]
async fn dolby_vision_avc_is_written_as_avc() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let avcc = [1, 0x64, 0, 0x1F, 0xFF, 0xE0, 0];
    let record = dolby_vision_box(b"dvcC", 9, 4, false, 2);
    let entry = visual_entry(b"dvav", 64, 48, &[mp4_box(b"avcC", &avcc), record]);
    let frames: [&[u8]; 2] = [&[0, 0, 0, 2, 0x65, 0x88], &[0, 0, 0, 2, 0x41, 0x9A]];
    let input = written(dir.path(), &Mp4File::new(vec![picture(entry, &frames)]));

    let (output, _) = remuxed(&tools, &input).await;
    let expected = WrittenTrack {
        codec_id: "V_MPEG4/ISO/AVC".to_owned(),
        codec_private: Some(avcc.to_vec()),
        frames: frames.map(<[u8]>::to_vec).to_vec(),
    };
    assert_eq!(written_tracks(&output), [expected]);
}

/// Dolby Vision AV1, under a `dav1` entry with its `dvvC`, comes out as
/// AV1: under the CodecID of AV1, with the `av1C` as its CodecPrivate, and
/// with its samples as its blocks
#[tokio::test]
async fn dolby_vision_av1_is_written_as_av1() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    // version 1, main profile, level 0, 4:2:0 of 8 bits
    let av1c = [0x81, 0x00, 0x0C, 0x00];
    let record = dolby_vision_box(b"dvvC", 10, 4, false, 1);
    let entry = visual_entry(b"dav1", 64, 48, &[mp4_box(b"av1C", &av1c), record]);
    // a temporal delimiter, and bytes the remux does not read
    let frames: [&[u8]; 2] = [
        &[0x12, 0x00, 0x32, 0x01, 0xAA],
        &[0x12, 0x00, 0x32, 0x01, 0xBB],
    ];
    let input = written(dir.path(), &Mp4File::new(vec![picture(entry, &frames)]));

    let (output, _) = remuxed(&tools, &input).await;
    let expected = WrittenTrack {
        codec_id: "V_AV1".to_owned(),
        codec_private: Some(av1c.to_vec()),
        frames: frames.map(<[u8]>::to_vec).to_vec(),
    };
    assert_eq!(written_tracks(&output), [expected]);
}

/// A video track keyed 1 of `entry` and of `frames`, 40 ms each. The first
/// is a sync sample
fn picture(entry: Vec<u8>, frames: &[&[u8]]) -> Mp4Track {
    let samples = frames.iter().enumerate().map(|(n, frame)| Mp4Sample {
        sync: n == 0,
        ..Mp4Sample::new(frame, 40)
    });
    let mut video = Mp4Track::new(1, b"vide", entry, 1000, samples.collect());
    (video.width, video.height) = (64, 48);

    video
}

/// A track whose sizes are in `stz2` is written, as a track of `stsz`
/// sizes is, in fields of 4, 8 and 16 bits. So is timed text under a
/// `subt` handler, ISO's handler of subtitles
#[tokio::test]
async fn compact_sample_sizes_and_timed_text_of_iso_are_written() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    for bits in [4, 8, 16] {
        let case = dir.path().join(format!("stz2-{bits}"));
        std::fs::create_dir(&case).unwrap();
        let config = [0x11, 0x90];
        let aac = sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&config))]);
        let lengths = [8, 13, 5];
        let frames =
            (lengths.iter().zip(0u8..)).map(|(len, n)| Mp4Sample::new(&vec![n; *len], 1024));
        let mut compact = Mp4Track::new(2, b"soun", aac, 48000, frames.collect());
        compact.compact_sizes = Some(bits);
        let cue = timed_text_sample("One", &[]);
        let cues = vec![Mp4Sample::new(&cue, 40), Mp4Sample::new(&cue, 40)];
        let text = Mp4Track::new(3, b"subt", timed_text_entry(), 1000, cues);
        let input = written(&case, &with_video(vec![compact, text]));

        let (output, warned) = remuxed(&tools, &input).await;
        let left_out = |warning: &Warning| matches!(warning, Warning::Mp4TrackLeftOut { .. });
        assert!(!warned.iter().any(left_out), "{bits}: {warned:?}");
        let written = written_tracks(&output);
        let codec_ids: Vec<&str> = written.iter().map(|t| t.codec_id.as_str()).collect();
        assert_eq!(
            codec_ids,
            ["V_MPEGH/ISO/HEVC", "A_AAC", "S_TEXT/UTF8"],
            "{bits}"
        );
        let sizes: Vec<usize> = written[1].frames.iter().map(Vec::len).collect();
        assert_eq!(sizes, lengths, "{bits}");
        assert_eq!(
            written[2].frames,
            [b"One".to_vec(), b"One".to_vec()],
            "{bits}"
        );
    }
}

/// A kept TTML track and a kept track of CEA-608 captions are left out,
/// with a warning that says what each is. The rest is written
#[tokio::test]
async fn a_kept_track_of_a_kind_matroska_does_not_carry_is_left_out_with_a_warning() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let cue = mp4_box(b"vttc", &mp4_box(b"payl", b"One"));
    let cues = || vec![Mp4Sample::new(&cue, 40), Mp4Sample::new(&cue, 40)];
    let namespace = b"http://www.w3.org/ns/ttml\0\0\0";
    let ttml = Mp4Track::new(
        2,
        b"subt",
        sample_entry(b"stpp", namespace, &[]),
        1000,
        cues(),
    );
    let captions = Mp4Track::new(3, b"clcp", sample_entry(b"c608", &[], &[]), 1000, cues());
    let input = written(dir.path(), &with_video(vec![ttml, captions]));

    let (output, warned) = remuxed(&tools, &input).await;
    let left_out = |track: TrackRef, uncarried| Warning::Mp4TrackLeftOut {
        track,
        kind: TrackKind::Subtitle,
        reason: LeftOut::Uncarried(uncarried),
    };
    let captioned = Uncarried::Handler(b"clcp".into());
    let expected = [
        left_out(TrackRef::input(1), Uncarried::Ttml),
        left_out(TrackRef::input(2), captioned),
    ];
    assert!(expected.iter().all(|w| warned.contains(w)), "{warned:?}");
    let codec_ids: Vec<String> = (written_tracks(&output).into_iter())
        .map(|t| t.codec_id)
        .collect();
    assert_eq!(codec_ids, ["V_MPEGH/ISO/HEVC"]);
}

/// A kept track of no samples is left out, with a warning. The rest is
/// written
#[tokio::test]
async fn a_kept_track_of_no_samples_is_left_out_with_a_warning() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let config = [0x11, 0x90];
    let aac = sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&config))]);
    let empty = Mp4Track::new(2, b"soun", aac, 48000, Vec::new());
    let input = written(dir.path(), &with_video(vec![empty]));

    let (output, warned) = remuxed(&tools, &input).await;
    let left_out = Warning::Mp4TrackLeftOut {
        track: TrackRef::input(1),
        kind: TrackKind::Audio,
        reason: LeftOut::NoSamples,
    };
    assert!(warned.contains(&left_out), "{warned:?}");
    assert_eq!(written_tracks(&output).len(), 1);
}

/// An AAC track keyed `track_id` of `frames` frames of 8 bytes
fn aac_track(track_id: u32, frames: u8) -> Mp4Track {
    let config = [0x11, 0x90];
    let aac = sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&config))]);
    let frames = (0..frames).map(|n| Mp4Sample::new(&[n; 8], 1024));

    Mp4Track::new(track_id, b"soun", aac, 48000, frames.collect())
}

/// `track` with its `stts` timing two of its samples alone. Its tables
/// disagree
fn timing_two(mut track: Mp4Track) -> Mp4Track {
    let stts = [&[0, 0, 0, 1][..], &[0, 0, 0, 2], &[0, 0, 4, 0]].concat();
    track.table_boxes = vec![mp4_full_box(b"stts", 0, 0, &stts)];

    track
}

/// A kept track that the reader does not serve refuses the job before it
/// starts, and the refusal names the track and the reader's reason. Each
/// kind of refusal once: an edit list the reader does not take, chunks of
/// two sample descriptions, a sound entry the reader has no row for, a
/// video entry the reader refuses, and tables that disagree. The video's
/// refusal is a refusal, and no warning that it is left out. The job
/// without the tracks is valid
#[tokio::test]
async fn a_kept_track_the_reader_does_not_serve_refuses_the_job() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let mut cut = aac_track(2, 4);
    cut.edits = Some(vec![Mp4Edit::new(20, 0), Mp4Edit::new(20, 2048)]);
    let mut two_descriptions = aac_track(3, 2);
    two_descriptions
        .entries
        .push(two_descriptions.entries[0].clone());
    two_descriptions.chunk_descriptions = vec![1, 2];
    let made_up = sound_entry(b"zqx7", 0, 2, 16, 48000, &[]);
    let sound = (0..2u8).map(|n| Mp4Sample::new(&[n; 8], 1024));
    let made_up = Mp4Track::new(4, b"soun", made_up, 48000, sound.collect());
    // MPEG-4 part 2 under a type of its own, which mkvmerge names
    let mut xvid = picture(visual_entry(b"XVID", 64, 48, &[]), &[&[0, 0, 1, 0xB6]]);
    xvid.track_id = 5;
    let disagreeing = timing_two(aac_track(6, 3));
    let tracks = vec![cut, two_descriptions, made_up, xvid, disagreeing];
    let input = written(dir.path(), &with_video(tracks));
    let source = probed(&tools, &input).await;
    let mut spec = RemuxSpec::keeping_all(&source, &input, dir.path().join("out.mkv"));

    let errors = spec.validate(&plan_context(&source)).unwrap_err();
    let refused = |place: u64, refusal: Mp4Refusal| SpecError::TrackRefused {
        track: TrackRef::input(place),
        refusal: TrackRefusal::Mp4(refusal),
    };
    let counts = source.tracks[5]
        .common()
        .unwrap()
        .mp4
        .unwrap()
        .table_mismatch;
    let expected = [
        refused(
            1,
            Mp4Refusal::Track(Refusal::Edits(EditRefusal::SeveralMediaEdits(2))),
        ),
        refused(
            2,
            Mp4Refusal::Track(Refusal::SampleDescriptions { count: 2, used: 2 }),
        ),
        refused(
            3,
            Mp4Refusal::Entry(EntryRefusal::UnknownEntry(FourCc(*b"zqx7"))),
        ),
        refused(
            4,
            Mp4Refusal::Entry(EntryRefusal::UnknownEntry(FourCc(*b"XVID"))),
        ),
        refused(5, Mp4Refusal::TablesDisagree(counts.unwrap())),
    ];
    assert_eq!(errors, expected);
    let found = warnings(&spec, &plan_context(&source));
    let left_out = |w: &Warning| matches!(w, Warning::Mp4TrackLeftOut { .. });
    assert!(!found.iter().any(left_out), "{found:?}");

    spec.select_tracks(&[TrackRef::input(0)]).unwrap();
    assert_eq!(spec.validate(&plan_context(&source)), Ok(()));
}

/// The encode of an MP4 track is fed the reader's blocks, so no encoded
/// track is left out. An encode of a track of no samples is refused, and
/// so is one of a track whose tables disagree. The track of no samples is
/// left out where the job keeps it as it is
#[tokio::test]
async fn an_encode_the_mux_cannot_feed_refuses_the_job() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let empty = aac_track(2, 0);
    let disagreeing = timing_two(aac_track(3, 3));
    let input = written(dir.path(), &with_video(vec![empty, disagreeing]));
    let source = probed(&tools, &input).await;
    let (empty, disagreeing) = (TrackRef::input(1), TrackRef::input(2));
    let mut spec = RemuxSpec::keeping_all(&source, &input, dir.path().join("out.mkv"));
    spec.transforms = [empty, disagreeing].map(flac_of).to_vec();

    let errors = spec.validate(&plan_context(&source)).unwrap_err();
    let counts = source.tracks[2]
        .common()
        .unwrap()
        .mp4
        .unwrap()
        .table_mismatch;
    let expected = [
        SpecError::TrackRefused {
            track: empty,
            refusal: TrackRefusal::Mp4(Mp4Refusal::NoSamples),
        },
        SpecError::TrackRefused {
            track: disagreeing,
            refusal: TrackRefusal::Mp4(Mp4Refusal::TablesDisagree(counts.unwrap())),
        },
    ];
    assert_eq!(errors, expected);
    let found = warnings(&spec, &plan_context(&source));
    let left_out = |w: &Warning| matches!(w, Warning::Mp4TrackLeftOut { .. });
    assert!(!found.iter().any(left_out), "{found:?}");

    // kept as it is, the track of no samples is left out
    let mut kept = RemuxSpec::keeping_all(&source, &input, dir.path().join("out.mkv"));
    kept.select_tracks(&[TrackRef::input(0), empty]).unwrap();
    assert_eq!(kept.validate(&plan_context(&source)), Ok(()));
}

/// The encode of `track` to FLAC
fn flac_of(track: TrackRef) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            encode: Some(AudioEncode {
                codec: AudioCodec::Flac,
                bitrate_kbps: None,
                downmix: None,
            }),
            ..AudioIntents::default()
        }),
    }
}

/// A derived track is fed its base track, so its refusal is its encode's:
/// a derived track of a track of no samples is refused, where the base
/// kept as it is is left out. A refused track and its derived track are
/// named once
#[tokio::test]
async fn a_derived_track_is_refused_as_its_encode_is_and_named_once_with_its_base() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let empty = aac_track(2, 0);
    let mut cut = aac_track(3, 4);
    cut.edits = Some(vec![Mp4Edit::new(20, 0), Mp4Edit::new(20, 2048)]);
    let input = written(dir.path(), &with_video(vec![empty, cut]));
    let source = probed(&tools, &input).await;
    let probes = std::slice::from_ref(&source);
    let (empty, cut) = (TrackRef::input(1), TrackRef::input(2));
    let (of_empty, of_cut) = (empty.nth_derived(1), cut.nth_derived(1));

    let mut spec = RemuxSpec::keeping_all(&source, &input, dir.path().join("out.mkv"));
    spec.select_tracks(&[TrackRef::input(0), empty]).unwrap();
    spec.keep_derived(of_empty, probes).unwrap();
    let errors = spec.validate(&plan_context(&source)).unwrap_err();
    let refused = SpecError::TrackRefused {
        track: of_empty,
        refusal: TrackRefusal::Mp4(Mp4Refusal::NoSamples),
    };
    assert!(errors.contains(&refused), "{errors:?}");
    let base_refused =
        |e: &SpecError| matches!(e, SpecError::TrackRefused { track, .. } if *track == empty);
    assert!(!errors.iter().any(base_refused), "{errors:?}");

    let mut spec = RemuxSpec::keeping_all(&source, &input, dir.path().join("out.mkv"));
    spec.select_tracks(&[TrackRef::input(0), cut]).unwrap();
    spec.keep_derived(of_cut, probes).unwrap();
    spec.transforms = vec![flac_of(of_cut)];
    let errors = spec.validate(&plan_context(&source)).unwrap_err();
    let named = |e: &&SpecError| matches!(e, SpecError::TrackRefused { .. });
    let named: Vec<&SpecError> = errors.iter().filter(named).collect();
    let edits = Refusal::Edits(EditRefusal::SeveralMediaEdits(2));
    let refused = SpecError::TrackRefused {
        track: cut,
        refusal: TrackRefusal::Mp4(Mp4Refusal::Track(edits)),
    };
    assert_eq!(named, [&refused]);
}

/// A file the reader reads nothing of refuses the job before it starts,
/// with the reader's reason. ffprobe reads the file. Its `elst` counts more
/// entries than it holds. An input the muxer reads for the output's title,
/// chapters and attachments refuses the job too, where it keeps no track
/// of the input
#[tokio::test]
async fn a_file_the_reader_reads_nothing_of_refuses_the_job() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let mut file = with_video(Vec::new());
    file.tracks[0].edits = Some(vec![Mp4Edit::new(120, 0)]);
    let mut bytes = file.bytes();
    let elst = bytes.windows(4).position(|w| w == b"elst").unwrap();
    // the entry count follows the box's version and flags
    bytes[elst + 8..elst + 12].copy_from_slice(&189u32.to_be_bytes());
    let input = dir.path().join("in.mp4");
    std::fs::write(&input, bytes).unwrap();
    let source = probed(&tools, &input).await;
    let failure = source.container.mp4_reader_failure.clone();
    let reason = failure.expect("the reader reads nothing of the file");
    let mut spec = RemuxSpec::keeping_all(&source, &input, dir.path().join("out.mkv"));

    let errors = spec.validate(&plan_context(&source)).unwrap_err();
    let refused = SpecError::FileRefused {
        path: input.clone(),
        refusal: FileRefusal::Mp4Unread { reason },
    };
    assert_eq!(errors, std::slice::from_ref(&refused));

    // the input with no track kept, beside a file the reader reads
    let extra_dir = dir.path().join("extra");
    std::fs::create_dir(&extra_dir).unwrap();
    let extra_path = written(&extra_dir, &with_video(Vec::new()));
    let extra = probed(&tools, &extra_path).await;
    spec.extras.push(extra_path);
    spec.tracks = vec![TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap()];
    let context = PlanContext {
        sources: vec![source.clone(), extra],
        ..plan_context(&source)
    };
    let errors = spec.validate(&context).unwrap_err();
    assert!(errors.contains(&refused), "{errors:?}");
}

/// A job that keeps a track of an MP4 file beside a file that remuxkit's
/// muxer does not read is refused by that file alone: here a Wave64 file,
/// which no reader takes. The MP4 file is not named. The job without the
/// other file's track is the muxer's
#[tokio::test]
async fn an_mp4_beside_a_file_the_muxer_does_not_read_is_refused_by_that_file() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let input = written(dir.path(), &with_video(Vec::new()));
    let tone = tone_inputs(1, 48000, "stereo");
    let pcm = ["-c:a", "pcm_s16le"];
    let args: Vec<&str> = tone.iter().map(String::as_str).chain(pcm).collect();
    let dub = ffmpeg_to_file(dir.path(), "dub.w64", &args);
    let source = probed(&tools, &input).await;
    let extra = probed(&tools, &dub).await;
    let mut spec = RemuxSpec::keeping_all(&source, &input, dir.path().join("out.mkv"));
    spec.extras.push(dub.clone());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());
    let context = PlanContext {
        sources: vec![source.clone(), extra],
        ..plan_context(&source)
    };

    // ffprobe's long name of the format [measured, ffprobe n8.1]
    let wave64 = Some("Sony Wave64".to_owned());
    let refused = SpecError::FileRefused {
        path: dub,
        refusal: FileRefusal::NoReader { format: wave64 },
    };
    assert_eq!(spec.validate(&context), Err(vec![refused]));
    spec.tracks.pop();
    assert_eq!(spec.validate(&context), Ok(()));
}

/// A QuickTime file's track whose `mdhd` states a Macintosh language code
/// is written in the language the probe gives it, which the dry run shows.
/// The reader's entry states none. The track is kept as it is, with its
/// name. A track whose `mdhd` states an ISO 639-2 code keeps it
#[tokio::test]
async fn a_track_of_a_macintosh_language_code_is_written_in_the_probes_language() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let mut french = aac_track(2, 3);
    // Macintosh language code 1
    french.language = 1;
    french.name = Some(b"Dub".to_vec());
    let mut german = aac_track(3, 3);
    // ger, in three letters of 5 bits each less 0x60
    german.language = (7 << 10) | (5 << 5) | 18;
    let mut file = with_video(vec![french, german]);
    file.brands = Some((*b"qt  ", vec![*b"qt  "]));
    let input = written(dir.path(), &file);
    let source = probed(&tools, &input).await;
    let probed_language = source.tracks[1].common().unwrap().language.clone();
    assert_eq!(probed_language.as_deref(), Some("fra"));

    let (output, _) = remuxed(&tools, &input).await;
    let entries = written_entries(&output);
    let languages: Vec<(Option<&str>, Option<&str>)> = (entries.iter())
        .map(|e| (e.language.as_deref(), e.language_bcp47.as_deref()))
        .collect();
    assert_eq!(
        languages,
        [
            (Some("und"), Some("und")),
            (Some("fre"), Some("fr")),
            (Some("ger"), Some("de")),
        ]
    );
    assert_eq!(entries[1].name.as_deref(), Some("Dub"));
}

/// What a Matroska file's entry states of a track, and the time and the
/// key flag of each of its blocks, in nanoseconds
#[derive(Debug)]
struct WrittenEntry {
    codec_id: String,
    enabled: bool,
    default: bool,
    language: Option<String>,
    language_bcp47: Option<String>,
    name: Option<String>,
    times: Vec<u64>,
}

/// The entry of each track of `file`, in the order of its entries
fn written_entries(file: &Path) -> Vec<WrittenEntry> {
    let mut demuxer = MatroskaFile::open(BufReader::new(File::open(file).unwrap())).unwrap();
    let scale = demuxer.info().timestamp_scale().get();
    let numbers: Vec<u64> = (demuxer.tracks().iter())
        .map(|track| track.track_number().get())
        .collect();
    let mut entries: Vec<WrittenEntry> = (demuxer.tracks().iter())
        .map(|track| WrittenEntry {
            codec_id: track.codec_id().to_owned(),
            enabled: track.flag_enabled(),
            default: track.flag_default(),
            language: track.language().map(str::to_owned),
            language_bcp47: track.language_bcp47().map(str::to_owned),
            name: track.name().map(str::to_owned),
            times: Vec::new(),
        })
        .collect();
    let mut frame = Frame::default();
    while demuxer.next_frame(&mut frame).unwrap() {
        let place = numbers.iter().position(|number| *number == frame.track);
        entries[place.unwrap()].times.push(frame.timestamp * scale);
    }

    entries
}

/// TrueHD and PCM beside video, each starting 500 ms late, keep where they
/// start, their flags, their language and their name. ffmpeg marks the
/// second sound track disabled, and no default one
#[tokio::test]
async fn truehd_and_pcm_beside_video_keep_their_start_flags_language_and_name() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let late_tone = |frequency: u32| {
        let source = format!("sine=frequency={frequency}:sample_rate=48000:duration=1");
        ["-itsoffset", "0.5", "-f", "lavfi", "-i", &source].map(str::to_owned)
    };
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=64x48:rate=25:duration=1",
    ];
    let streams = [
        "-map",
        "0",
        "-map",
        "1",
        "-map",
        "2",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "log-level=error",
        "-c:a:0",
        "truehd",
        "-c:a:1",
        "pcm_s24le",
        "-ac",
        "2",
        "-strict",
        "experimental",
        "-metadata:s:a:0",
        "language=fre",
        "-metadata:s:a:0",
        "title=First dub",
        "-metadata:s:a:1",
        "language=ger",
        "-disposition:a:0",
        "default",
        "-disposition:a:1",
        "0",
    ];
    let (first, second) = (late_tone(440), late_tone(660));
    let args: Vec<&str> = (picture.iter().copied())
        .chain(first.iter().map(String::as_str))
        .chain(second.iter().map(String::as_str))
        .chain(streams)
        .collect();
    let input = ffmpeg_to_file(dir.path(), "in.mp4", &args);

    let (output, _) = remuxed(&tools, &input).await;
    let entries = written_entries(&output);
    let [video, truehd, pcm] = &entries[..] else {
        panic!("three tracks: {entries:?}");
    };
    assert_eq!(video.times.first(), Some(&0));
    assert_eq!(
        (truehd.codec_id.as_str(), pcm.codec_id.as_str()),
        ("A_TRUEHD", "A_PCM/INT/LIT")
    );
    for sound in [truehd, pcm] {
        let starts = sound.times.first().copied().unwrap_or_default();
        assert!(starts.abs_diff(500_000_000) < 2_000_000, "{sound:?}");
    }
    assert_eq!(
        (truehd.enabled, truehd.default, pcm.enabled, pcm.default),
        (true, true, false, false)
    );
    assert_eq!(
        (truehd.language.as_deref(), pcm.language.as_deref()),
        (Some("fre"), Some("ger"))
    );
    assert_eq!(
        (truehd.name.as_deref(), pcm.name.as_deref()),
        (Some("First dub"), None)
    );
}

/// An MP4 track's name is its `udta/name`. ffmpeg writes no name into an
/// encode, and the encode of the track has the name all the same. A clear
/// takes that name off
#[tokio::test]
async fn an_encoded_mp4_track_has_the_name_of_its_udta() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let tone = tone_inputs(1, 48000, "stereo");
    let titled = ["-c:a", "aac", "-metadata:s:a:0", "title=Commentary"];
    let args: Vec<&str> = tone.iter().map(String::as_str).chain(titled).collect();
    let input = ffmpeg_to_file(dir.path(), "in.mp4", &args);
    let source = probed(&tools, &input).await;
    let output = dir.path().join("out.mkv");
    let mut spec = RemuxSpec::keeping_all(&source, &input, &output);
    spec.transforms = vec![flac_of(TrackRef::input(0))];

    run_clean(&tools, &spec).await;
    let entries = written_entries(&output);
    assert_eq!(
        (entries[0].codec_id.as_str(), entries[0].name.as_deref()),
        ("A_FLAC", Some("Commentary"))
    );

    spec.tracks[0].name = Edit::Clear;
    let cleared = Change::Name {
        track: TrackRef::input(0),
        kind: TrackKind::Audio,
        from: Some("Commentary".to_owned()),
        to: None,
    };
    assert!(changes(&spec, &plan_context(&source)).contains(&cleared));
}
