use std::path::{Path, PathBuf};

use super::tests::{assert_hdr10plus_then_rpu_on_each_frame, run_clean, whole_job_tools};
use super::video_encode_tests::assert_record_10_1;
use crate::dovi::{Av1c, NalBuf, ObuBuf, T35Buf, from_hdr10plus_sei, obus, rpu_info};
use crate::probe::{self, HdrFormat, MediaInfo, VideoTrack};
use crate::spec::{
    ActiveArea, DolbyVision, DvTarget, Hdr10Plus, Intents, PeakSource, RemuxSpec, RpuSource,
    TrackRef, TrackTransform, VideoIntents,
};
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DecodedFrameMetadata, DynamicHdrAv1Source, DynamicMetadataObu,
    av1_units, dav1d_frame_metadata, matroska_av1_codec_private, rpu_level1_average,
    shown_frame_metadata,
};
use crate::testing::{self, hdr10plus_frame, hdr10plus_json, rpu_file_of, rpu_nal, run_mkvmerge};
use crate::tools::Tools;

const VIDEO: TrackRef = TrackRef::input(0);

/// The L5 offsets of the edit of the RPUs
pub(super) const OFFSETS: ActiveArea = ActiveArea::Offsets {
    left: 0,
    right: 0,
    top: 8,
    bottom: 8,
};

/// The average maxRGB of the HDR10+ JSON's entry of frame `index`
pub(super) fn json_average(index: usize) -> u32 {
    700 + index as u32
}

/// The synthetic AV1 source, written into `dir`, and the probe of its
/// Matroska file
pub(super) async fn av1_source(tools: &Tools, dir: &Path) -> (DynamicHdrAv1Source, MediaInfo) {
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir);
    let probe = probe::probe_with(tools, &source.matroska).await.unwrap();

    (source, probe)
}

/// mkvmerge's mux of the synthetic source's IVF file, written into `dir`
/// as `muxed.mkv`. Its av1C holds the first unit's RPU and HDR10+
pub(super) fn ivf_muxed_by_mkvmerge(
    tools: &Tools,
    source: &DynamicHdrAv1Source,
    dir: &Path,
) -> PathBuf {
    let muxed = dir.join("muxed.mkv");
    let (output, ivf) = (muxed.to_string_lossy(), source.ivf.to_string_lossy());
    run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &output, &ivf]);

    muxed
}

/// The config OBUs of the av1C of `file` that hold no RPU or HDR10+
pub(super) fn static_config_obus(file: &Path) -> Vec<ObuBuf> {
    let av1c = matroska_av1_codec_private(file);
    let config = obus(Av1c::read(&av1c).unwrap().config_obus).unwrap();
    (config.iter())
        .filter(|obu| obu.dynamic_metadata().unwrap().is_none())
        .map(|obu| obu.bytes.to_vec())
        .collect()
}

/// The spec that keeps every track of `probe`, read from `input`, in
/// `output`, and takes the video through `set`
pub(super) fn converting_spec(
    probe: &MediaInfo,
    input: &Path,
    output: &Path,
    set: VideoIntents,
) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, input, output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(set),
    }];

    spec
}

/// Runs the job of `spec` with `tools`, which must verify clean, and
/// returns the probe of `output`
pub(super) async fn run_into(tools: &Tools, spec: &RemuxSpec, output: &Path) -> MediaInfo {
    run_clean(tools, spec).await;

    probe::probe_with(tools, output).await.unwrap()
}

/// A Matroska file whose track 0 is AV1, as the jobs of a test convert it
struct Av1Input<'a> {
    tools: &'a Tools,
    path: &'a Path,
    probe: &'a MediaInfo,
    /// Where the outputs go
    dir: &'a Path,
}

impl Av1Input<'_> {
    /// Converts the AV1 track with `set` into `<case>.mkv`. The job must
    /// succeed and verify clean. Returns the output and its probe
    async fn convert(&self, case: &str, set: VideoIntents) -> (PathBuf, MediaInfo) {
        let output = self.dir.join(format!("{case}.mkv"));
        let spec = converting_spec(self.probe, self.path, &output, set);
        let written = run_into(self.tools, &spec, &output).await;

        (output, written)
    }
}

/// The RPU NAL of the shown frame of each of the AV1 units of `file`, and
/// the HDR10+ metadata before it as its T.35 payload. Each frame holds
/// HDR10+, then its RPU, or one of them alone
pub(super) fn written_metadata(file: &Path) -> Vec<(Option<T35Buf>, Option<NalBuf>)> {
    let frames = shown_frame_metadata(&av1_units(file));

    (frames.into_iter().enumerate())
        .map(|(frame, metadata)| match &metadata[..] {
            [
                DynamicMetadataObu::Hdr10Plus(t35),
                DynamicMetadataObu::Rpu(rpu),
            ] => (Some(t35.clone()), Some(rpu.clone())),
            [DynamicMetadataObu::Hdr10Plus(t35)] => (Some(t35.clone()), None),
            [DynamicMetadataObu::Rpu(rpu)] => (None, Some(rpu.clone())),
            _ => panic!("frame {frame} holds HDR10+, then its RPU: {metadata:?}"),
        })
        .collect()
}

/// The T.35 payload of the HDR10+ metadata of each frame of `source`
pub(super) fn own_hdr10plus(source: &DynamicHdrAv1Source) -> Vec<Option<T35Buf>> {
    (source.hdr10plus.iter())
        .map(|sei| Some(from_hdr10plus_sei(sei).unwrap()))
        .collect()
}

/// What libdav1d decodes onto each frame of the source without its RPUs:
/// the HDR10+ of the source's frame alone
pub(super) fn decoded_hdr10plus_alone() -> Vec<DecodedFrameMetadata> {
    (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(|frame| DecodedFrameMetadata {
            hdr10plus_averages: vec![DynamicHdrAv1Source::hdr10plus_average(frame)],
            dolby_vision_entries: 0,
        })
        .collect()
}

/// What libdav1d decodes onto each frame of the source with its RPUs alone
pub(super) fn decoded_rpus_alone() -> Vec<DecodedFrameMetadata> {
    let rpu_alone = DecodedFrameMetadata {
        hdr10plus_averages: Vec::new(),
        dolby_vision_entries: 1,
    };

    vec![rpu_alone; DYNAMIC_HDR_AV1_FRAMES]
}

/// Track 0 of `probe`, its video
pub(super) fn video_of(probe: &MediaInfo) -> &VideoTrack {
    probe.video(0).expect("the file has its video")
}

/// Runs with MKVToolNix and MediaInfo in tools/. The Matroska copy changes
/// the metadata of the synthetic AV1 source's track, as it does an HEVC
/// track's: its RPUs removed, its HDR10+ dropped, an L5 edit, an RPU file,
/// an HDR10+ JSON and RPUs generated from its HDR10+. Each job verifies
/// clean. Each frame holds what the job wrote, and the record follows the
/// RPUs
#[tokio::test]
async fn each_metadata_change_of_an_av1_track_in_the_copy_verifies_clean() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = av1_source(&tools, dir.path()).await;
    let input = Av1Input {
        tools: &tools,
        path: &source.matroska,
        probe: &probe,
        dir: dir.path(),
    };
    let own_rpus = || source.rpus.iter().cloned().map(Some);
    let dolby_vision = |dolby_vision| VideoIntents {
        dolby_vision: Some(dolby_vision),
        ..VideoIntents::default()
    };
    let hdr10plus = |hdr10plus| VideoIntents {
        hdr10plus: Some(hdr10plus),
        ..VideoIntents::default()
    };

    // the RPUs removed: the record goes, and HDR10+ stays
    let removed = DolbyVision {
        target: DvTarget::Removed,
        ..DolbyVision::default()
    };
    let (output, written) = input.convert("removed", dolby_vision(removed)).await;
    let video = video_of(&written);
    assert_eq!(
        (video.hdr, video.rpu, video.dovi.is_some()),
        (HdrFormat::Hdr10Plus, None, false)
    );
    let hdr10plus_alone: Vec<_> = own_hdr10plus(&source)
        .into_iter()
        .map(|t35| (t35, None))
        .collect();
    assert_eq!(written_metadata(&output), hdr10plus_alone);
    assert_eq!(dav1d_frame_metadata(&output), decoded_hdr10plus_alone());

    // HDR10+ dropped: each frame keeps its own RPU byte for byte
    let (output, written) = input.convert("dropped", hdr10plus(Hdr10Plus::Drop)).await;
    assert_record_10_1(&written, &output, "HDR10+ dropped");
    let rpus_alone: Vec<_> = own_rpus().map(|rpu| (None, rpu)).collect();
    assert_eq!(written_metadata(&output), rpus_alone);

    // an L5 edit of the track's own RPUs
    let offsets = DolbyVision {
        active_area: Some(OFFSETS),
        ..DolbyVision::default()
    };
    let (output, written) = input.convert("level5", dolby_vision(offsets)).await;
    assert_record_10_1(&written, &output, "L5");
    // the record is the source's: 10.1 at level 1, without an EL
    let record = video_of(&written).dovi.as_ref().expect("a record");
    let fields = (record.profile, record.level, record.compat_id);
    assert_eq!(fields, (10, 1, 1));
    assert!(record.rpu_present && record.bl_present && !record.el_present);
    for (frame, (t35, rpu)) in written_metadata(&output).into_iter().enumerate() {
        assert_eq!(t35, own_hdr10plus(&source)[frame], "frame {frame}");
        let rpu = rpu.expect("an RPU");
        let level1 = DynamicHdrAv1Source::level1_average(frame);
        assert_eq!(rpu_level1_average(&rpu), level1, "frame {frame}");
        let area = rpu_info(&rpu).unwrap().active_area;
        assert_eq!(area, Some(OFFSETS.offsets()), "frame {frame}");
    }

    // an RPU file in place of the track's own
    let file_rpu = rpu_nal("green-mile");
    let rpu_file = dir.path().join("in.rpu.bin");
    let file_rpus = vec![file_rpu.clone(); DYNAMIC_HDR_AV1_FRAMES];
    std::fs::write(&rpu_file, rpu_file_of(&file_rpus)).unwrap();
    let from_file = DolbyVision {
        source: RpuSource::File(rpu_file),
        ..DolbyVision::default()
    };
    let (output, written) = input.convert("rpu-file", dolby_vision(from_file)).await;
    assert_record_10_1(&written, &output, "RPU file");
    let file_written: Vec<_> = (own_hdr10plus(&source).into_iter())
        .map(|t35| (t35, Some(file_rpu.clone())))
        .collect();
    assert_eq!(written_metadata(&output), file_written);

    // an HDR10+ JSON in place of the track's own, before each frame's RPU
    let json = dir.path().join("in.json");
    let frames: Vec<String> = (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(|frame| hdr10plus_frame(json_average(frame)))
        .collect();
    std::fs::write(&json, hdr10plus_json(&frames)).unwrap();
    let (output, written) = input
        .convert("json", hdr10plus(Hdr10Plus::File(json)))
        .await;
    assert_record_10_1(&written, &output, "HDR10+ JSON");
    let rpus = written_metadata(&output).into_iter().map(|(_, rpu)| rpu);
    assert!(rpus.eq(own_rpus()), "each frame keeps its own RPU");
    let averages: Vec<u32> = (0..DYNAMIC_HDR_AV1_FRAMES).map(json_average).collect();
    assert_hdr10plus_then_rpu_on_each_frame(&output, &averages, |_, _| {});

    // RPUs generated from the track's own HDR10+
    let generated = DolbyVision {
        source: RpuSource::Hdr10Plus {
            peak: PeakSource::Histogram,
            file: None,
        },
        ..DolbyVision::default()
    };
    let (output, written) = input.convert("generated", dolby_vision(generated)).await;
    assert_record_10_1(&written, &output, "generated");
    for (frame, (t35, rpu)) in written_metadata(&output).into_iter().enumerate() {
        assert_eq!(t35, own_hdr10plus(&source)[frame], "frame {frame}");
        let rpu = rpu.expect("a generated RPU");
        assert_eq!(rpu_info(&rpu).unwrap().profile, 8, "frame {frame}");
        assert_ne!(rpu, source.rpus[frame], "frame {frame} is generated");
    }
}

/// Runs with MKVToolNix and MediaInfo in tools/. mkvmerge muxes the IVF
/// file of the synthetic AV1 source, and copies the first unit's RPU and
/// HDR10+ into the av1C. A drop and an L5 edit in the copy each take both
/// out of the av1C, which keeps its other config OBUs. Each job verifies
/// clean
#[tokio::test]
async fn a_change_in_the_copy_takes_the_old_metadata_out_of_mkvmerges_av1c() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let muxed = ivf_muxed_by_mkvmerge(&tools, &source, dir.path());
    let probe = probe::probe_with(&tools, &muxed).await.unwrap();
    let in_band = video_of(&probe).av1_in_band.expect("the stream's values");
    assert!(
        in_band.dynamic_metadata_in_av1c,
        "mkvmerge's av1C holds both"
    );

    let kept = static_config_obus(&muxed);
    let input = Av1Input {
        tools: &tools,
        path: &muxed,
        probe: &probe,
        dir: dir.path(),
    };

    let dropped = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..VideoIntents::default()
    };
    let offsets = VideoIntents {
        dolby_vision: Some(DolbyVision {
            active_area: Some(OFFSETS),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    for (case, set) in [("dropped", dropped), ("level5", offsets)] {
        let (output, written) = input.convert(case, set).await;
        // the av1C holds no RPU or HDR10+, and keeps its other config OBUs
        assert_record_10_1(&written, &output, case);
        assert_eq!(static_config_obus(&output), kept, "{case}");
    }
}
