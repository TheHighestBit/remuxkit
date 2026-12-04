//! Which files of sound alone that an earlier build left to mkvmerge go
//! through ffmpeg's pipe into the muxer now, and which keep mkvmerge: held
//! against the kinds this build compared with mkvmerge v100 [measured]

use std::path::Path;

use super::piped_sound_tests::{frames_of, on_the_pipe, planned, sound_file};
use crate::mux::{PipedSound, Source};
use crate::probe::{self, EndTag, MediaInfo, Track};
use crate::spec::RemuxSpec;
use crate::testing;

/// The ticks a second in which ffmpeg's raw reader times a bare AC-3,
/// E-AC-3 or DTS file (`libavformat/rawdec.c`)
const TICKS: u64 = 90_000;

/// What the plan tells the mux of the one sound track of `file`
fn sound_of(file: &MediaInfo) -> PipedSound {
    let spec = RemuxSpec::keeping_all(file, "in.snd", "out.mkv");
    let Source::Remuxed(remuxing) = &planned(&spec, std::slice::from_ref(file)).sources[0] else {
        panic!("{file:?}");
    };

    remuxing.sound[0]
}

/// A bare AC-3, E-AC-3 or DTS file at a rate whose frame lasts no whole
/// number of ticks of 90 kHz goes through ffmpeg's pipe. The mux learns
/// that ffmpeg times its frames in those ticks. Each rate of each codec is
/// carried: AC-3's three (ATSC A/52), E-AC-3's half rates (ATSC A/52,
/// Annex E), and the rates of a DTS core (ETSI TS 102 114)
#[test]
fn a_bare_file_at_any_rate_of_its_codec_goes_through_ffmpegs_pipe() {
    let mut cases = vec![
        ("ac3", "ac3", 44_100, None),
        ("ac3", "ac3", 32_000, None),
        ("eac3", "eac3", 44_100, frames_of(1536, 44_100)),
    ];
    for rate in [24_000, 22_050, 16_000] {
        cases.push(("eac3", "eac3", rate, frames_of(1536, rate)));
    }
    for rate in [8000, 16_000, 32_000, 11_025, 22_050, 44_100, 12_000, 24_000] {
        cases.push(("dts", "dts", rate, frames_of(512, rate)));
    }

    for (format, codec, rate, first_frame) in cases {
        let file = sound_file(format, codec, rate, first_frame);
        assert!(on_the_pipe(&file), "{format} at {rate}");

        let sound = sound_of(&file);
        assert!(sound.counted, "{format} at {rate}");
        assert_eq!(
            sound.ffmpeg_ticks_a_second,
            Some(TICKS),
            "{format} at {rate}"
        );
    }
}

/// A WAV file of PCM in each form mkvmerge reads goes through ffmpeg's
/// pipe, and so does one of AC-3. A WAV file of DTS keeps mkvmerge:
/// ffmpeg reads the DTS of IEC 61937 bursts in PCM as DTS, where mkvmerge
/// writes the PCM [measured]. ffmpeg reads PCM of 24 bits in 32 as
/// `pcm_f24le`, where mkvmerge writes 32-bit integers [measured]. mkvmerge
/// reads no ADPCM, A-law or MP3 of a WAV file, nor E-AC-3 [measured]
#[test]
fn a_wav_file_of_each_form_of_pcm_and_of_ac3_goes_through_ffmpegs_pipe() {
    let carried = [
        ("pcm_u8", None),
        ("pcm_s16le", None),
        ("pcm_s24le", None),
        ("pcm_s32le", None),
        ("pcm_f32le", None),
        ("pcm_f64le", None),
        ("ac3", frames_of(1536, 48_000)),
    ];
    for (codec, first_frame) in carried {
        let file = sound_file("wav", codec, 48_000, first_frame);
        assert!(on_the_pipe(&file), "{codec}");
        // ffmpeg times a WAV file's packets by their samples
        assert_eq!(sound_of(&file).ffmpeg_ticks_a_second, None, "{codec}");
    }

    let kept = [
        ("dts", frames_of(512, 48_000)),
        ("pcm_f24le", None),
        ("adpcm_ms", None),
        ("pcm_alaw", None),
        ("mp3", None),
        ("eac3", frames_of(1536, 48_000)),
    ];
    for (codec, first_frame) in kept {
        let file = sound_file("wav", codec, 48_000, first_frame);
        assert!(!on_the_pipe(&file), "{codec}");
    }
}

/// A FLAC file that ends with tags goes through ffmpeg's pipe where the
/// probe read how many bytes they take. One whose tags do not each state
/// their length keeps mkvmerge
#[test]
fn a_flac_file_with_tags_at_its_end_goes_through_ffmpegs_pipe_where_their_length_is_known() {
    let cases = [
        (Some(EndTag::Id3v1), Some(128), true),
        (Some(EndTag::Ape), Some(72), true),
        (Some(EndTag::Id3v2), Some(320), true),
        (None, None, true),
        (Some(EndTag::Id3v1), None, false),
        (Some(EndTag::Ape), None, false),
    ];

    for (end_tag, end_tag_bytes, carried) in cases {
        let mut file = sound_file("flac", "flac", 44_100, None);
        file.container.end_tag = end_tag;
        file.container.end_tag_bytes = end_tag_bytes;

        assert_eq!(on_the_pipe(&file), carried, "{end_tag:?} {end_tag_bytes:?}");
    }
}

/// A bare AC-3 or E-AC-3 file whose first packet is no frame goes through
/// ffmpeg's pipe. The read leaves that packet out. A bare TrueHD file with
/// AC-3 frames among its units keeps mkvmerge, and one without them goes
/// through ffmpeg's pipe
#[test]
fn a_bare_ac3_file_with_bytes_ahead_of_its_first_frame_goes_through_ffmpegs_pipe() {
    for (format, first_frame) in [("ac3", None), ("eac3", frames_of(1536, 48_000))] {
        let mut file = sound_file(format, format, 48_000, first_frame);
        let Track::Audio(sound) = &mut file.tracks[0] else {
            unreachable!();
        };
        sound.starts_with_a_frame = Some(false);
        assert!(on_the_pipe(&file), "{format}");
    }

    for (with_ac3, carried) in [(false, true), (true, false)] {
        let mut file = sound_file("truehd", "truehd", 48_000, None);
        file.container.truehd_with_ac3 = with_ac3;
        assert_eq!(on_the_pipe(&file), carried, "{with_ac3}");
    }
}

/// The fixture `name` of `tests/fixtures/piped-sound`
fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-sound");

    std::fs::read(path.join(name)).unwrap()
}

/// The probe reads the tags at the end of a FLAC file that the linked
/// ffmpeg writes: an APE tag of an item of 21 bytes and its footer of 32,
/// and an ID3v1 tag of 128 bytes, take 181 bytes. The file goes through
/// ffmpeg's pipe
#[tokio::test]
async fn the_probe_tells_the_plan_how_many_bytes_the_tags_at_a_flac_files_end_take() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=44100:duration=1";
    let plain = testing::ffmpeg_to_file(
        dir.path(),
        "plain.flac",
        &["-f", "lavfi", "-i", tone, "-c:a", "flac", "-f", "flac"],
    );
    let ape = {
        let item = [&7u32.to_le_bytes()[..], &[0; 4], b"Title\0", b"A title"].concat();
        let fields = [2000, item.len() as u32 + 32, 1, 0]
            .map(u32::to_le_bytes)
            .concat();
        [item, b"APETAGEX".to_vec(), fields, vec![0; 8]].concat()
    };
    let mut id3v1 = b"TAG".to_vec();
    id3v1.resize(128, 0);
    let flac = dir.path().join("tagged.flac");
    let tags = [ape, id3v1].concat();
    std::fs::write(&flac, [std::fs::read(plain).unwrap(), tags].concat()).unwrap();

    let file = probe::probe_with(&testing::dev_tools(), &flac)
        .await
        .unwrap();

    assert_eq!(file.container.end_tag, Some(EndTag::Id3v1));
    assert_eq!(file.container.end_tag_bytes, Some(181));
    assert!(on_the_pipe(&file));
}

/// ffmpeg's parser passes over the bytes ahead of a bare TrueHD file's
/// first access unit with a major sync, so the first packet the probe
/// reads starts with a whole unit [measured]. The file holds no AC-3 frame,
/// and goes through ffmpeg's pipe
#[tokio::test]
async fn a_bare_truehd_file_with_bytes_ahead_of_its_first_unit_goes_through_ffmpegs_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ahead.thd");
    std::fs::write(&path, [vec![0; 1000], fixture("tone.thd")].concat()).unwrap();

    let file = probe::probe_with(&testing::dev_tools(), &path)
        .await
        .unwrap();

    assert_eq!(file.container.format.as_deref(), Some("truehd"));
    assert!(!file.container.truehd_with_ac3);
    let Track::Audio(sound) = &file.tracks[0] else {
        panic!("{:?}", file.tracks);
    };
    assert_eq!(sound.starts_with_a_frame, Some(true));
    assert!(on_the_pipe(&file));
}

/// ffmpeg gives the bytes ahead of a bare E-AC-3 file's first frame as a
/// packet of their own [measured]. The probe reads the first frame behind
/// them: six blocks of 256 samples at 48 kHz (ATSC A/52, Annex E), which
/// the mux counts the file's frames by. The file goes through ffmpeg's
/// pipe
#[tokio::test]
async fn the_probe_reads_the_first_frame_of_an_eac3_file_behind_bytes_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let eac3 = testing::ffmpeg_to_file(
        dir.path(),
        "tone.eac3",
        &[
            "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "eac3", "-f", "eac3",
        ],
    );
    let path = dir.path().join("ahead.eac3");
    let ahead = b"no frame here, ".repeat(67);
    std::fs::write(&path, [ahead, std::fs::read(eac3).unwrap()].concat()).unwrap();

    let file = probe::probe_with(&testing::dev_tools(), &path)
        .await
        .unwrap();

    let Track::Audio(sound) = &file.tracks[0] else {
        panic!("{:?}", file.tracks);
    };
    assert_eq!(sound.starts_with_a_frame, Some(false));
    let read = sound.first_frame.map(|frame| (frame.samples, frame.rate));
    assert_eq!(read, Some((1536, 48_000)));
    assert!(on_the_pipe(&file));
}
