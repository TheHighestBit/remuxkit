use std::path::Path;

use muxkit::encoding::unread_encoding;

use crate::ops::mux;
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, TrackCommon};
use crate::spec::{Destination, Encode, Intents, RemuxSpec, TrackRef, TrackSelection};

/// Estimate of the output size
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Estimate {
    pub input_bytes: Option<u64>,
    pub output_bytes: Option<u64>,
}

impl Estimate {
    /// Bytes the remux sheds; `None` when either side is unknown
    pub fn saves(&self) -> Option<u64> {
        Some(self.input_bytes?.saturating_sub(self.output_bytes?))
    }
}

/// Container size minus every dropped track and attachment, plus every
/// borrowed track and attached file, and what the tracks that come out
/// plain grow by.
///
/// Only a new file has a size to estimate: in place and untouched leave
/// it empty and the frontends have nothing to show
pub fn estimate(spec: &RemuxSpec, context: &PlanContext) -> Estimate {
    if !matches!(spec.destination, Destination::NewFile { .. }) {
        return Estimate {
            input_bytes: None,
            output_bytes: None,
        };
    }

    let probes = &context.sources;
    let input_bytes = probes[0].container.size_bytes;
    let (before, after): (Vec<_>, Vec<_>) = encoded(spec, probes).unzip();

    // summing Options: None as soon as one is None
    let shed: Option<u64> = sizes(spec, 0, &probes[0], false)
        .chain(
            probes[0]
                .attachments
                .iter()
                .filter(|a| !spec.kept_attachments().any(|id| id == a.id))
                .map(|a| a.size),
        )
        .chain(before)
        .sum();
    let added: Option<u64> = probes
        .iter()
        .enumerate()
        .skip(1)
        .flat_map(|(source, probe)| sizes(spec, source, probe, true))
        .chain(spec.attached_files().map(|(path, _)| file_size(path)))
        .chain(after)
        .chain(inflated(spec, probes).map(Some))
        .sum();

    // added first: a borrowed encoded track is added, then shed, whole
    Estimate {
        input_bytes,
        output_bytes: input_bytes
            .zip(shed)
            .zip(added)
            .map(|((input, shed), added)| (input + added).saturating_sub(shed)),
    }
}

/// What each kept track that is stored under zlib grows by in a file
/// remuxkit's muxer writes, which holds every track plain. A track's
/// statistics count its frames as they are plain
/// (`src/merge/packet.cpp:44-53`), and zlib stores a PGS track in a little
/// over half of that [measured: 499 KB of 917 KB]. So the track grows by
/// about half its size. A track of unknown size counts for nothing. An
/// encoded track counts at the size of its encode (`encoded`)
fn inflated<'a>(spec: &'a RemuxSpec, probes: &'a [MediaInfo]) -> impl Iterator<Item = u64> + 'a {
    let muxed = mux::muxes(spec, probes);
    let encoded = |t: &TrackSelection| spec.transform(t.track_ref()).and_then(Intents::encode);
    let kept = spec
        .tracks
        .iter()
        .filter(move |t| muxed && encoded(t).is_none());

    kept.filter_map(move |selection| {
        let probe = probes.get(selection.source)?;
        let (_, common) = probe.track(selection.id)?;
        let encodings = &common.content_encodings;
        let zlib = encodings.iter().any(|e| (e.kind, e.algorithm) == (0, 0));
        // a track with an encoding the reader does not undo stays as it is
        let undone = (encodings.iter()).all(|e| unread_encoding(e.kind, e.algorithm).is_none());

        (zlib && undone)
            .then(|| probe.track_size(common))?
            .map(|size| size / 2)
    })
}

/// The kept tracks the spec encodes. Each gives the size of the track it
/// replaces, 0 for a derived track, then its size once encoded
fn encoded<'a>(
    spec: &'a RemuxSpec,
    probes: &'a [MediaInfo],
) -> impl Iterator<Item = (Option<u64>, Option<u64>)> + 'a {
    spec.tracks.iter().filter_map(move |t| {
        let encode = spec.transform(t.track_ref()).and_then(Intents::encode)?;
        let probe = probes.get(t.source)?;
        let (_, common) = probe.track(t.id)?;
        // an encode replaces its track. A derived track replaces nothing
        let replaced = if t.track_ref().is_derived() {
            Some(0)
        } else {
            probe.track_size(common)
        };

        Some((replaced, encoded_size(encode, common, probe)))
    })
}

/// The size of the track `common` of `probe` once `encode` has encoded
/// it. It is the encode's bitrate times the track's length. It is `None`
/// when the encode has no bitrate or the length is unknown. A lossless
/// audio encode has no bitrate, and neither has a video encode
pub fn encoded_size(encode: Encode, common: &TrackCommon, probe: &MediaInfo) -> Option<u64> {
    let Encode::Audio(audio) = encode else {
        return None;
    };
    let kbps = audio.bitrate_kbps?;
    // a bare stream's length is its file's
    let secs = (common.duration_secs.or(probe.container.duration_secs))
        .filter(|secs| secs.is_finite() && *secs >= 0.0)?;

    Some((f64::from(kbps) * 1000.0 / 8.0 * secs).round() as u64)
}

/// An attached file's size on disk, when it exists
fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

/// The sizes of `probe`'s selectable tracks the spec does (`kept`) or
/// does not keep
fn sizes<'a>(
    spec: &'a RemuxSpec,
    source: usize,
    probe: &'a MediaInfo,
    kept: bool,
) -> impl Iterator<Item = Option<u64>> + 'a {
    probe.selectable().filter_map(move |(_, common)| {
        let track = TrackRef::new(source, u64::from(common.index));
        let selected = spec.tracks.iter().any(|s| s.track_ref() == track);

        (selected == kept).then(|| probe.track_size(common))
    })
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use super::*;
    use crate::spec::{AttachmentSelection, AudioIntents, Destination, TrackSelection};
    use crate::testing::{attachment, audio, info, plan_context, subtitle, video};

    /// Video 0 (2 GB), audio 1 (100 MB), audio 2 (unknown), an attachment
    fn probe() -> MediaInfo {
        let mut v = video(0);
        v.common_mut().unwrap().size_bytes = Some(2_000_000_000);
        let mut a1 = audio(1);
        a1.common_mut().unwrap().size_bytes = Some(100_000_000);
        let mut probe = info(vec![v, a1, audio(2)]);
        let mut att = attachment(1);
        att.size = Some(50_000_000);
        probe.attachments.push(att);
        probe.container.size_bytes = Some(2_150_000_000);
        probe
    }

    #[test]
    fn in_place_estimates_nothing() {
        let probe = probe();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.destination = Destination::InPlace;
        assert_eq!(
            estimate(&spec, &plan_context(&probe)),
            Estimate {
                input_bytes: None,
                output_bytes: None
            }
        );
    }

    #[test]
    fn keeping_everything_costs_the_input() {
        let probe = probe();
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let e = estimate(&spec, &plan_context(&probe));
        assert_eq!(e.input_bytes, Some(2_150_000_000));
        assert_eq!(e.output_bytes, Some(2_150_000_000));
        assert_eq!(e.saves(), Some(0));
    }

    #[test]
    fn dropped_tracks_come_off_the_input() {
        let probe = probe();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.select_tracks(&[0, 2].map(TrackRef::input)).unwrap();
        let e = estimate(&spec, &plan_context(&probe));
        assert_eq!(e.output_bytes, Some(2_050_000_000));
        assert_eq!(e.saves(), Some(100_000_000));
    }

    /// A file the muxer writes holds every track plain. A track stored
    /// under zlib grows by about half the size its statistics count, which
    /// is its plain size. A bzlib track stays as it is stored, and so does
    /// every track of a file mkvmerge writes, as it writes each one whose
    /// input is no Matroska file
    #[test]
    fn a_track_that_comes_out_inflated_counts_for_what_it_grows_by() {
        use crate::probe::TrackEncoding;
        let compressed = |algorithm| TrackEncoding { kind: 0, algorithm };
        let in_a_file_of = |format: &str, algorithm| {
            let mut pgs = subtitle(3);
            let common = pgs.common_mut().unwrap();
            common.size_bytes = Some(30_000_000);
            common.content_encodings = vec![compressed(algorithm)];
            let mut probe = probe();
            probe.tracks.push(pgs);
            probe.container.format = Some(format.to_owned());
            crate::testing::number_as_mkvmerge(&mut probe);
            probe
        };
        let with_subtitles = |algorithm| in_a_file_of("matroska,webm", algorithm);
        let output_of = |probe: &MediaInfo, to: &str| {
            let spec = RemuxSpec::keeping_all(probe, "in.mkv", to);
            estimate(&spec, &plan_context(probe)).output_bytes
        };

        let zlib = with_subtitles(0);
        assert_eq!(output_of(&zlib, "out.mkv"), Some(2_165_000_000));
        assert_eq!(
            output_of(&in_a_file_of("mpegts", 0), "out.mkv"),
            Some(2_150_000_000)
        );
        assert_eq!(
            output_of(&with_subtitles(1), "out.mkv"),
            Some(2_150_000_000)
        );
    }

    #[test]
    fn attachments_count_both_ways() {
        let probe = probe();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.attachments.clear();
        let e = estimate(&spec, &plan_context(&probe));
        assert_eq!(e.output_bytes, Some(2_100_000_000));
        assert_eq!(e.saves(), Some(50_000_000));

        // an attached file adds its size on disk
        let dir = std::env::temp_dir().join("remuxkit-estimate-attach");
        std::fs::create_dir_all(&dir).unwrap();
        let cover = dir.join("cover.png");
        std::fs::write(&cover, [0u8; 4_000]).unwrap();
        spec.attachments.push(AttachmentSelection::Attach {
            path: cover,
            name: None,
        });
        assert_eq!(
            estimate(&spec, &plan_context(&probe)).output_bytes,
            Some(2_100_004_000)
        );

        // a file that is not there makes the output unknown
        spec.attachments.push(AttachmentSelection::Attach {
            path: dir.join("missing.png"),
            name: None,
        });
        assert_eq!(estimate(&spec, &plan_context(&probe)).output_bytes, None);

        // so does dropping an attachment of unknown size
        let mut blind = probe;
        blind.attachments.push(attachment(2));
        let mut spec = RemuxSpec::keeping_all(&blind, "in.mkv", "out.mkv");
        spec.attachments.clear();
        assert_eq!(estimate(&spec, &plan_context(&blind)).output_bytes, None);
    }

    #[test]
    fn an_unknown_dropped_track_makes_the_output_unknown() {
        let probe = probe();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.select_tracks(&[0, 1].map(TrackRef::input)).unwrap();
        let e = estimate(&spec, &plan_context(&probe));
        assert_eq!(e.input_bytes, Some(2_150_000_000));
        assert_eq!(e.output_bytes, None);
        assert_eq!(e.saves(), None);

        let mut blind = probe;
        blind.container.size_bytes = None;
        let spec = RemuxSpec::keeping_all(&blind, "in.mkv", "out.mkv");
        assert_eq!(
            estimate(&spec, &plan_context(&blind)),
            Estimate {
                input_bytes: None,
                output_bytes: None
            }
        );
    }

    #[test]
    fn borrowed_tracks_go_on_top() {
        // extra.mkv: audio 0 (300 MB), subtitle 1 (unknown)
        let mut a0 = audio(0);
        a0.common_mut().unwrap().size_bytes = Some(300_000_000);
        let context = PlanContext {
            sources: vec![probe(), info(vec![a0, subtitle(1)])],
            ..PlanContext::default()
        };
        let mut spec = RemuxSpec::keeping_all(&context.sources[0], "in.mkv", "out.mkv");
        spec.extras.push("extra.mkv".into());
        spec.tracks
            .push(TrackSelection::keeping_from(1, &context.sources[1].tracks[0]).unwrap());
        spec.select_tracks(&[TrackRef::input(0), TrackRef::input(2), TrackRef::new(1, 0)])
            .unwrap();
        let e = estimate(&spec, &context);
        assert_eq!(e.input_bytes, Some(2_150_000_000));
        assert_eq!(e.output_bytes, Some(2_350_000_000));
        assert_eq!(e.saves(), Some(0));

        // borrowing a track of unknown size makes the output unknown
        spec.tracks
            .push(TrackSelection::keeping_from(1, &context.sources[1].tracks[1]).unwrap());
        assert_eq!(estimate(&spec, &context).output_bytes, None);
    }

    #[test]
    fn a_video_encode_makes_the_output_size_unknown() {
        use crate::spec::{
            Preset, TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
        };
        let input = probe();
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert!(
            estimate(&spec, &plan_context(&input))
                .output_bytes
                .is_some()
        );

        let encode = VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            quality: 25,
            preset: Some(Preset::SvtAv1(4)),
            crop: None,
            scale: None,
            fel: None,
            parallelism: None,
        };
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                encode: Some(encode),
                ..VideoIntents::default()
            }),
        }];
        let e = estimate(&spec, &plan_context(&input));
        assert_eq!((e.input_bytes, e.output_bytes), (Some(2_150_000_000), None));
    }

    #[test]
    fn a_derived_track_adds_its_encode_and_replaces_nothing() {
        use crate::spec::{AudioCodec, AudioEncode, TrackTransform};
        let mut probe = probe();
        probe.tracks[1].common_mut().unwrap().duration_secs = Some(1000.0);
        let derived = TrackRef::input(1).nth_derived(1);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.keep_derived(derived, from_ref(&probe)).unwrap();
        spec.transforms.push(TrackTransform {
            track: derived,
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec: AudioCodec::Ac3,
                    bitrate_kbps: Some(640),
                    downmix: None,
                }),
                ..AudioIntents::default()
            }),
        });

        // 640 kbps over 1000 s, beside the 100 MB track it is made from
        assert_eq!(
            estimate(&spec, &plan_context(&probe)).output_bytes,
            Some(2_150_000_000 + 80_000_000)
        );
    }

    #[test]
    fn an_encoded_track_trades_its_size_for_its_bitrate() {
        use crate::spec::{AudioCodec, AudioEncode, TrackTransform};
        let encode = |track, codec, bitrate_kbps| TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec,
                    bitrate_kbps,
                    downmix: None,
                }),
                ..AudioIntents::default()
            }),
        };
        let lasting = |mut track: crate::probe::Track, secs| {
            track.common_mut().unwrap().duration_secs = secs;
            track
        };

        // audio 1, 100 MB over 1000 s, at 256 kbps comes out at 32 MB
        let mut input = probe();
        input.tracks[1] = lasting(input.tracks[1].clone(), Some(1000.0));
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        spec.transforms = vec![encode(TrackRef::input(1), AudioCodec::Opus, Some(256))];
        let e = estimate(&spec, &plan_context(&input));
        assert_eq!(e.output_bytes, Some(2_082_000_000));
        assert_eq!(e.saves(), Some(68_000_000));

        // lossless, or of unknown length, it has no size yet
        spec.transforms = vec![encode(TrackRef::input(1), AudioCodec::Flac, None)];
        assert_eq!(estimate(&spec, &plan_context(&input)).output_bytes, None);
        input.tracks[1] = lasting(input.tracks[1].clone(), None);
        spec.transforms = vec![encode(TrackRef::input(1), AudioCodec::Opus, Some(256))];
        assert_eq!(estimate(&spec, &plan_context(&input)).output_bytes, None);

        // a borrowed track comes in at its encoded size, however big it was
        let mut big = lasting(audio(0), Some(1000.0));
        big.common_mut().unwrap().size_bytes = Some(3_000_000_000);
        let context = PlanContext {
            sources: vec![probe(), info(vec![big])],
            ..PlanContext::default()
        };
        let mut spec = RemuxSpec::keeping_all(&context.sources[0], "in.mkv", "out.mkv");
        spec.add_extra("extra.mkv".into(), &context.sources[1]);
        let borrowed = TrackRef::new(1, 0);
        spec.transforms = vec![encode(borrowed, AudioCodec::Ac3, Some(640))];
        assert_eq!(
            estimate(&spec, &context).output_bytes,
            Some(2_150_000_000 + 80_000_000)
        );
    }

    #[test]
    fn a_bare_stream_is_as_big_as_its_file() {
        let mut srt = info(vec![subtitle(0)]);
        srt.container.size_bytes = Some(40_000);
        let context = PlanContext {
            sources: vec![probe(), srt],
            ..PlanContext::default()
        };
        let mut spec = RemuxSpec::keeping_all(&context.sources[0], "in.mkv", "out.mkv");
        spec.add_extra("subs.srt".into(), &context.sources[1]);
        assert_eq!(estimate(&spec, &context).output_bytes, Some(2_150_040_000));
    }
}
