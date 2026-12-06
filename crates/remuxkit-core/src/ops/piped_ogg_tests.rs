//! Which Ogg files ffmpeg's pipe carries into the muxer, and which are
//! refused, by what the probe reads of them: an Ogg file of one Opus, FLAC
//! or Vorbis stream that starts at 0, and no file of more than one stream, with
//! a hole, with a cover picture, or with chapters in its comments

use std::num::NonZeroU64;
use std::sync::Arc;

use super::graph::anchor;
use super::mux::muxes;
use super::remux_refusals_tests::{piped_file_refused, piped_track_refused};
use super::{OggRefusal, PipedFileRefusal, PipedTrackRefusal, Step, compile};
use crate::mux::{Mux, PipedClock, Source};
use crate::plan::PlanContext;
use crate::probe::{self, FfprobeValue, MediaInfo, OggFacts, Track};
use crate::spec::RemuxSpec;
use crate::testing::{self, audio, ffmpeg_to_file, info, plan_context};

/// What the probe reads of an Ogg file of one stream that has each of its
/// pages, and whose comments name no chapter. A file of any count of
/// packets is carried
const WHOLE: OggFacts = OggFacts {
    streams: 1,
    missing_page: false,
    chapter_comments: false,
    opus_rate_unspecified: false,
    packets: 0,
};

/// An Ogg file whose one track, at index 0, is sound of `codec` at 48 kHz,
/// and of which the probe read `ogg`
fn ogg_file(codec: &str, ogg: Option<OggFacts>) -> MediaInfo {
    let mut track = audio(0);
    let Track::Audio(sound) = &mut track else {
        unreachable!();
    };
    sound.common.codec = codec.to_owned();
    sound.common.start_secs = Some(0.0);
    sound.sample_rate = Some(48_000);
    let mut file = info(vec![track]);
    file.container.format = Some("ogg".to_owned());
    file.container.start_secs = Some(0.0);
    file.container.duration_secs = Some(60.0);
    file.container.ogg = ogg;

    file
}

/// Whether the muxer writes the output of a job that keeps every track of
/// `file`
fn on_the_pipe(file: &MediaInfo) -> bool {
    let spec = RemuxSpec::keeping_all(file, "in.ogg", "out.mkv");

    muxes(&spec, std::slice::from_ref(file))
}

/// The mux of the job that keeps every track of `file`
fn planned(file: &MediaInfo) -> Mux {
    let spec = RemuxSpec::keeping_all(file, "in.ogg", "out.mkv");
    let context = PlanContext {
        sources: vec![file.clone()],
        ..plan_context(file)
    };
    let graph = compile(&spec, &context, anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// An Ogg file of one Opus, FLAC or Vorbis stream goes through ffmpeg's
/// pipe. It keeps its own times, on the clock of its granule positions, and
/// each packet is counted from 0. The mux takes the probe's count of the
/// packets that end in the file's pages. A Speex stream is refused
#[test]
fn an_ogg_file_of_one_opus_flac_or_vorbis_stream_goes_through_ffmpegs_pipe() {
    for codec in ["opus", "flac", "vorbis"] {
        let file = ogg_file(
            codec,
            Some(OggFacts {
                packets: 57,
                ..WHOLE
            }),
        );
        assert!(on_the_pipe(&file), "{codec}");

        let Source::Remuxed(remuxing) = &planned(&file).sources[0] else {
            panic!("{codec}");
        };
        assert_eq!(remuxing.clock, PipedClock::OggGranules, "{codec}");
        assert_eq!(remuxing.moved_nanos, 0, "{codec}");
        let packets = remuxing.ogg_packets.map(NonZeroU64::get);
        assert_eq!(packets, Some(57), "{codec}");
        assert!(remuxing.sound.iter().all(|sound| sound.counted), "{codec}");
    }

    let speex = PipedTrackRefusal::CodecNotCarried {
        codec: "speex".to_owned(),
        kind: "an Ogg file",
    };
    let refused = piped_track_refused(&ogg_file("speex", Some(WHOLE)));
    assert_eq!(refused, Some(speex));
}

/// Why ffmpeg's pipe does not carry the Ogg file of `file`
fn ogg_refused(file: &MediaInfo) -> Option<OggRefusal> {
    match piped_file_refused(file)? {
        PipedFileRefusal::Ogg(refusal) => Some(refusal),
        _ => None,
    }
}

/// mkvmerge writes each stream of an Ogg file of several as a track, and
/// the first link of a chained file alone [measured]. ffmpeg's stream of a
/// chained file goes back in time at the second link. A file with a page
/// missing, one whose comments name chapters, one of Opus whose input
/// sample rate is not stated, and one whose pages the probe could not read
/// are refused too, each by what it is
#[test]
fn an_ogg_file_of_several_streams_or_with_a_hole_or_chapters_is_refused() {
    let facts = |streams, missing_page, chapter_comments, opus_rate_unspecified| OggFacts {
        streams,
        missing_page,
        chapter_comments,
        opus_rate_unspecified,
        packets: 0,
    };
    for (ogg, refusal) in [
        (
            Some(facts(2, false, false, false)),
            OggRefusal::SeveralStreams,
        ),
        (Some(facts(1, true, false, false)), OggRefusal::MissingPage),
        (
            Some(facts(1, false, true, false)),
            OggRefusal::ChapterComments,
        ),
        (
            Some(facts(1, false, false, true)),
            OggRefusal::OpusRateUnspecified,
        ),
        (None, OggRefusal::PagesUnread),
    ] {
        assert_eq!(
            ogg_refused(&ogg_file("opus", ogg)),
            Some(refusal),
            "{ogg:?}"
        );
    }

    let mut two_tracks = ogg_file("opus", Some(WHOLE));
    two_tracks.tracks.push(two_tracks.tracks[0].clone());
    two_tracks.tracks[1].common_mut().unwrap().index = 1;
    assert_eq!(ogg_refused(&two_tracks), Some(OggRefusal::SeveralStreams));
}

/// A file whose first page's granule position says samples came before it
/// starts later than 0. mkvmerge keeps that start, and the muxer counts
/// from 0 [measured]. Such a file is refused. So is a file that starts
/// before 0, as a copy cut out of a longer file does, and a file whose
/// start the probe did not read. So is a file with a picture among its
/// comments, which mkvmerge writes as an attachment
#[test]
fn an_ogg_file_that_does_not_start_at_0_or_holds_a_picture_is_refused() {
    let started_at = |start_secs: Option<f64>| {
        let mut file = ogg_file("opus", Some(WHOLE));
        file.container.start_secs = start_secs;

        ogg_refused(&file)
    };
    assert_eq!(started_at(Some(0.0)), None);
    assert_eq!(started_at(Some(0.6)), Some(OggRefusal::StartsLate));
    assert_eq!(started_at(Some(-0.5)), Some(OggRefusal::StartsEarly));
    assert_eq!(started_at(None), Some(OggRefusal::StartUnknown));

    let mut covered = ogg_file("opus", Some(WHOLE));
    covered.container.attached_pictures = true;
    assert_eq!(ogg_refused(&covered), Some(OggRefusal::CoverPicture));
}

/// mkvmerge looks a LANGUAGE comment up as a code of ISO 639 or as a
/// language's name, where ffmpeg writes it as the track's language as it
/// is. A code in lowercase reads alike to both [measured: `fre`, `de`].
/// Any other value is refused
#[test]
fn an_ogg_file_whose_language_comment_is_no_code_is_refused() {
    for (language, carried) in [
        ("fre", true),
        ("de", true),
        ("German", false),
        ("Eng", false),
        ("eng [English]", false),
        ("xyz", false),
    ] {
        let mut file = ogg_file("opus", Some(WHOLE));
        let tags = vec![(
            "LANGUAGE".to_owned(),
            FfprobeValue::Scalar(serde_json::json!(language)),
        )];
        let printed = vec![("tags".to_owned(), FfprobeValue::Object(tags))];
        file.tracks[0].common_mut().unwrap().ffprobe = Some(Arc::new(printed));

        assert_eq!(on_the_pipe(&file), carried, "{language}");
        let refusal = (!carried).then(|| OggRefusal::LanguageNotACode {
            language: language.to_owned(),
        });
        assert_eq!(ogg_refused(&file), refusal, "{language}");
    }
}

/// The letters of base64 (RFC 4648, 4)
const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `bytes` in base64, padded (RFC 4648, 4)
fn base64(bytes: &[u8]) -> String {
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk.iter().enumerate().fold(0u32, |value, (nth, byte)| {
            value | u32::from(*byte) << (16 - 8 * nth)
        });
        for nth in 0..4 {
            let letter = match nth <= chunk.len() {
                true => BASE64[(value >> (18 - 6 * nth) & 0x3F) as usize] as char,
                false => '=',
            };
            text.push(letter);
        }
    }

    text
}

/// A METADATA_BLOCK_PICTURE comment's value: a FLAC PICTURE block of a
/// front cover of 16 by 16 pixels, `png`, in base64 (the FLAC format,
/// METADATA_BLOCK_PICTURE)
fn picture_comment(png: &[u8]) -> String {
    let mut block = 3u32.to_be_bytes().to_vec();
    block.extend(9u32.to_be_bytes());
    block.extend(b"image/png");
    block.extend(0u32.to_be_bytes());
    for value in [16u32, 16, 24, 0, png.len() as u32] {
        block.extend(value.to_be_bytes());
    }
    block.extend(png);

    format!("METADATA_BLOCK_PICTURE={}", base64(&block))
}

/// The probe reads an Opus file that the linked ffmpeg wrote as one stream
/// that has each of its pages. A cover picture among its comments is a
/// stream ffprobe lists as attached, and the file is refused. The probe
/// reads no pages of a file of two streams, which is refused too
#[tokio::test]
async fn the_probe_reads_an_ogg_files_streams_and_its_cover_picture() {
    let dir = tempfile::tempdir().unwrap();
    let tone = ["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=1"];
    let plain = ffmpeg_to_file(
        dir.path(),
        "plain.opus",
        &[&tone[..], &["-c:a", "libopus"]].concat(),
    );
    let png = ffmpeg_to_file(
        dir.path(),
        "cover.png",
        &["-f", "lavfi", "-i", "color=size=16x16", "-frames:v", "1"],
    );
    let picture = picture_comment(&std::fs::read(png).unwrap());
    let codec = ["-c:a", "libopus", "-metadata", &picture];
    let covered = ffmpeg_to_file(dir.path(), "covered.opus", &[&tone[..], &codec].concat());
    let two = ffmpeg_to_file(
        dir.path(),
        "two.opus",
        &[
            &tone[..],
            &tone,
            &["-map", "0", "-map", "1", "-c:a", "libopus"],
        ]
        .concat(),
    );

    let tools = testing::dev_tools();
    let plain = probe::probe_with(&tools, &plain).await.unwrap();
    let plain_facts = plain
        .container
        .ogg
        .map(|ogg| OggFacts { packets: 0, ..ogg });
    assert_eq!(plain_facts, Some(WHOLE));
    assert!(!plain.container.attached_pictures);
    assert!(on_the_pipe(&plain));

    let covered = probe::probe_with(&tools, &covered).await.unwrap();
    assert!(covered.container.attached_pictures);
    assert_eq!(covered.tracks.len(), 1);
    assert_eq!(ogg_refused(&covered), Some(OggRefusal::CoverPicture));

    let two = probe::probe_with(&tools, &two).await.unwrap();
    assert_eq!(two.tracks.len(), 2);
    assert_eq!(two.container.ogg, None);
    assert_eq!(ogg_refused(&two), Some(OggRefusal::SeveralStreams));
}
