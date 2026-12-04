use std::path::PathBuf;

use super::graph::Graph;
use super::mkvmerge_move::{copy_start_nanos, moves_by_ffprobe_starts};
use super::remux::header_check;
use super::transform::{
    bakes_mp4_video, converts_mp4_video, point_selection_at_scratch, scratch_probe,
};
use crate::backends::mkvmerge::nearest_signed_millis;
use crate::changes;
use crate::extract::{TrackFile, codec_in_wav};
use crate::job::Divergence;
use crate::probe::{
    AudioTrack, HdrFormat, MediaInfo, MkvmergeMislabel, Mp4Answer, Track, TrackCommon, VideoTrack,
};
use crate::spec::{Edit, Intents, RemuxSpec, TrackFlag, TrackRef, TrackSelection};

/// How far the track of a scratch file may start from where verify expects
/// it, in seconds. Its sync is rounded to the millisecond. So are the
/// output's times beside a video. The video's start in the output is
/// rounded too
const SCRATCH_START_SLACK_SECS: f64 = 0.002;

/// The CodecIDs under which mkvmerge passes a QuickTime sample entry
/// through. Players decode neither
const QUICKTIME_CODEC_IDS: [&str; 2] = ["A_QUICKTIME", "V_QUICKTIME"];

/// A track mkvmerge would write mislabelled from its MP4 file. The job's
/// extraction of the file writes it to a scratch file, which mkvmerge
/// reads in the track's place
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelabelledTrack {
    pub(crate) track: TrackRef,
    /// The track's `tkhd` track_ID
    pub(crate) number: u64,
    /// A `.thd` file of TrueHD, a `.wav` file of PCM, or a `.mkv` file of
    /// the video alone
    pub(crate) path: PathBuf,
    /// The kind of file `path` is
    pub(crate) file: TrackFile,
}

/// What mkvmerge reads of the scratch file of a relabelled track
#[derive(Debug, Clone, Copy)]
struct ScratchRead {
    /// The CodecID mkvmerge writes of the file
    codec_id: &'static str,
    /// The file's format, as ffprobe names it
    format: &'static str,
    /// The kind of file the extraction writes
    file: TrackFile,
    /// The extension of the file's name
    extension: &'static str,
}

/// Where verify expects the track of a scratch file to start
pub(super) struct ScratchPlacement {
    /// Where mkvmerge would start its copy of the MP4's track in the output,
    /// moved by the track's sync, in seconds
    pub(super) start_secs: f64,
    /// When the first video track starts: where its source file puts it in
    /// the output, then where the output has it
    pub(super) video_starts: (f64, f64),
}

/// The tracks `spec` keeps that mkvmerge would write mislabelled from their
/// MP4 files, each with its scratch file named in `graph`. `probes` holds
/// the probe of each source
pub(super) fn relabelled_tracks(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    graph: &mut Graph,
) -> Vec<RelabelledTrack> {
    let mut relabelled: Vec<RelabelledTrack> = Vec::new();
    for track in spec.tracks.iter().map(TrackSelection::track_ref) {
        // validation refuses a track kept twice
        if relabelled.iter().any(|r| r.track == track) {
            continue;
        }

        let Some(probe) = probes.get(track.source) else {
            continue;
        };
        let number = probe.track(track.id).and_then(|(_, common)| common.number);
        let read = relabelled_codec_id(spec, probe, track).and_then(read_from_scratch);
        let (Some(number), Some(read)) = (number, read) else {
            continue;
        };

        // the scratch files are named before any step is added, so they
        // share an index. The track tells them apart
        let path = graph.scratch_path(&format!("{track}.{}", read.extension));
        relabelled.push(RelabelledTrack {
            track,
            number,
            path,
            file: read.file,
        });
    }

    relabelled
}

/// The CodecID mkvmerge writes of the scratch file of `track`, a track of
/// file `probe` that `spec` keeps and mkvmerge would write mislabelled:
/// `A_TRUEHD` of a `.thd` file, `A_PCM/INT/LIT` or `A_PCM/FLOAT/IEEE` of a
/// `.wav` file, `V_MPEG4/ISO/AVC` or `V_AV1` of a Matroska file of the
/// video alone. The Matroska file holds each block at its time after
/// mkvmerge's move of the MP4's tracks.
///
/// It is `None` for each of these tracks:
/// - one the output takes from its own file, from its encode, or from the
///   stream a pass writes of it;
/// - one remuxkit's reader does not extract. mkvmerge then copies it
///   mislabelled;
/// - one of a codec the extraction writes no scratch file of
///   (`has_scratch_file`). mkvmerge then copies it mislabelled;
/// - one of no samples. mkvmerge leaves it out of its output, and reads no
///   scratch file of no samples;
/// - a video of a file whose move cannot be known, since remuxkit's reader
///   does not time every track the move counts
pub(crate) fn relabelled_codec_id(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
) -> Option<&'static str> {
    let kept = spec.new_file_keeps(track) && probe.container.is_mp4();
    if !kept || encoded_or_converted(spec, probe, track) {
        return None;
    }

    let (_, common) = probe.track(track.id)?;
    let facts = common.mp4?;
    let empty = facts.first_block_nanos.is_none() || common.frames == Some(0);
    if facts.mkvmerge_mislabel.is_none() || facts.extraction != Mp4Answer::Served || empty {
        return None;
    }

    let timed_by_ffprobe = moves_by_ffprobe_starts(spec, probe, track.source);
    if facts.mkvmerge_mislabel == Some(MkvmergeMislabel::QuickTimeVideo) && timed_by_ffprobe {
        return None;
    }

    read_from_scratch(common.codec_id.as_deref()?).map(|read| read.codec_id)
}

/// How mkvmerge writes `track`, a track of file `probe` that `spec` keeps,
/// when the output takes the track from mkvmerge's own read of its MP4
/// file and mkvmerge writes it mislabelled. The plan warns of such a track.
/// `None` for a track the output encodes, converts or relabels. `None` for
/// a derived track, which is an encode's. `None` for a track of no samples,
/// and for a track mkvmerge does not read. mkvmerge leaves either out
pub(crate) fn left_mislabelled(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
) -> Option<MkvmergeMislabel> {
    if !spec.new_file_keeps(track) || encoded_or_converted(spec, probe, track) {
        return None;
    }

    let (_, common) = probe.track(track.id)?;
    if common.frames == Some(0) || relabelled_codec_id(spec, probe, track).is_some() {
        return None;
    }

    let facts = common.mp4?;

    (facts.unread_by_mkvmerge.is_none())
        .then_some(facts.mkvmerge_mislabel)
        .flatten()
}

/// Whether mkvmerge leaves `track`, a track of file `probe` that `spec`
/// keeps, out of the output. mkvmerge writes nothing of a track of an MP4
/// that holds what it does not read (`Mp4Facts::unread_by_mkvmerge`). The
/// output takes such a track from mkvmerge's read of its MP4 unless it
/// takes it from a scratch file (`taken_from_scratch`). The plan warns of
/// such a track. mkvmerge is not asked for it, and verify does not count it
pub(crate) fn left_out_by_mkvmerge(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    let facts = probe.track(track.id).and_then(|(_, common)| common.mp4);
    let unread = facts.is_some_and(|facts| facts.unread_by_mkvmerge.is_some());

    unread
        && probe.container.is_mp4()
        && spec.new_file_keeps(track)
        && !taken_from_scratch(spec, probe, track)
}

/// Whether the output of `spec` takes `track`, a track of file `probe`,
/// from a scratch file in place of mkvmerge's read of the file: from its
/// encode, its bake or a pass (`encoded_or_converted`), or from its
/// relabelled copy (`relabelled_codec_id`). `false` for a track the output
/// does not keep
pub(crate) fn taken_from_scratch(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    encoded_or_converted(spec, probe, track) || relabelled_codec_id(spec, probe, track).is_some()
}

/// Whether the output of `spec` keeps `track`, a track of file `probe`,
/// and takes it from its encode or its bake, or from the stream a pass
/// writes of it. A derived track is an encode's
pub(crate) fn encoded_or_converted(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    let encoded = spec.transform(track).and_then(Intents::encode).is_some();
    let made = track.is_derived() || encoded || converts_mp4_video(spec, probe, track);

    spec.new_file_keeps(track) && made
}

/// Whether the extraction writes a scratch file of a track of `codec_id`
/// that mkvmerge would write mislabelled (`read_from_scratch`)
pub(crate) fn has_scratch_file(codec_id: &str) -> bool {
    read_from_scratch(codec_id).is_some()
}

/// What mkvmerge reads of the scratch file of a track of `codec_id`.
/// mkvmerge reads a WAV file's samples as little-endian
/// (`wav_pcm_demuxer.cpp:40`). A video goes into a Matroska file of its
/// own, under the entry remuxkit's reader makes of it. `None` for a codec
/// the reader writes no scratch file of
fn read_from_scratch(codec_id: &str) -> Option<ScratchRead> {
    let of_codec = |codec_id, format, extension| ScratchRead {
        codec_id,
        format,
        file: TrackFile::OfCodec,
        extension,
    };
    let matroska = |codec_id| ScratchRead {
        codec_id,
        format: "matroska,webm",
        file: TrackFile::Matroska,
        extension: "mkv",
    };

    match codec_id {
        "A_TRUEHD" => Some(of_codec("A_TRUEHD", "truehd", "thd")),
        "A_PCM/FLOAT/IEEE" => Some(of_codec("A_PCM/FLOAT/IEEE", "wav", "wav")),
        "A_PCM/INT/LIT" => Some(of_codec("A_PCM/INT/LIT", "wav", "wav")),
        "V_MPEG4/ISO/AVC" => Some(matroska("V_MPEG4/ISO/AVC")),
        "V_AV1" => Some(matroska("V_AV1")),
        _ => None,
    }
}

/// Whether the scratch file of `track`, a track of file `probe` that `spec`
/// relabels, converts or bakes, takes its place in the output from
/// ffprobe's starts. That move stands in when remuxkit's reader does not
/// time a track the move counts. mkvmerge places its copy of the MP4's
/// track by its own starts, which can differ
pub(crate) fn placed_by_ffprobe_starts(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
) -> bool {
    let scratch = relabelled_codec_id(spec, probe, track).is_some()
        || converts_mp4_video(spec, probe, track)
        || bakes_mp4_video(spec, probe, track);

    scratch && moves_by_ffprobe_starts(spec, probe, track.source)
}

/// Points the selection in `lowered` of each of `relabelled`, tracks of
/// `spec`, at its scratch file. Each scratch file becomes an extra of
/// `lowered`, with its probe added to `probes`. The selection keeps its
/// options and its place (`point_selection_at_scratch`). Returns the sync
/// of each scratch file's track, in milliseconds.
///
/// mkvmerge's MP4 reader gives its copy of a track the track's language
/// and its name (`r_qtmp4.cpp:2086-2090`). mkvmerge's MP4 reader sets no
/// flag that remuxkit edits, so mkvmerge gives the copy its own defaults.
/// mkvmerge gives the scratch file's track those defaults too. So a flag
/// the spec keeps stays kept.
///
/// mkvmerge starts the samples of a `.thd` or a `.wav` file at 0. The sync
/// puts the first sample where mkvmerge would put the first block of its
/// copy of the MP4's track (`copy_start_nanos`). mkvmerge takes a sync in
/// whole milliseconds, the nearest to the time. A Matroska file of a video
/// holds its blocks' times, and takes no sync. Its file id goes into
/// `scratch_matroska`
pub(super) fn read_relabelled_from_scratch(
    spec: &RemuxSpec,
    lowered: &mut RemuxSpec,
    probes: &mut Vec<MediaInfo>,
    scratch_matroska: &mut Vec<usize>,
    relabelled: &[RelabelledTrack],
) -> Vec<(TrackRef, i64)> {
    let mut moved_ms = Vec::new();
    for relabelled in relabelled {
        let track = relabelled.track;
        let Some(probe) = probes.get(track.source) else {
            continue;
        };
        let read = relabelled_codec_id(spec, probe, track).and_then(read_from_scratch);
        let mut made = match (probe.audio(track.id), probe.video(track.id)) {
            (Some(audio), _) => Track::Audio(audio.clone()),
            (_, Some(video)) => Track::Video(Box::new(video.clone())),
            (None, None) => continue,
        };
        let (Some(read), Some(common)) = (read, made.common()) else {
            continue;
        };

        let start = copy_start_nanos(spec, probe, track.source, common);
        let container = probe.container.clone();
        let to = TrackRef::new(lowered.extras.len() + 1, 0);
        let flags = (lowered.track(track)).map(|kept| TrackFlag::ALL.map(|flag| kept.flag(flag)));
        if !point_selection_at_scratch(lowered, track, to, common, &container) {
            continue;
        }

        // the pointing gives each kept flag ffprobe's value, which follows
        // the MP4's `tkhd`. mkvmerge's copy has mkvmerge's defaults
        if let (Some(flags), Some(selection)) = (flags, lowered.track_mut(to)) {
            for (flag, edit) in TrackFlag::ALL.into_iter().zip(flags) {
                *selection.flag_mut(flag) = edit;
            }
        }

        lowered.extras.push(relabelled.path.clone());
        let ms = nearest_signed_millis(start.unwrap_or(0));
        match read.file {
            TrackFile::OfCodec if ms != 0 => moved_ms.push((to, ms)),
            TrackFile::OfCodec => {}
            TrackFile::Matroska => scratch_matroska.push(to.source),
        }

        as_scratch_track(&mut made, read);
        probes.push(scratch_probe(read.format, vec![made]));
    }

    moved_ms
}

/// Changes `made`, the probe of a track of an MP4 file, to describe the
/// track of its scratch file, which mkvmerge reads as `read`. It is the
/// file's track 0, under the CodecID mkvmerge writes of it. A video's
/// DefaultDuration is cleared. The blocks keep their times, which a
/// DefaultDuration on the command line would count anew from 0
fn as_scratch_track(made: &mut Track, read: ScratchRead) {
    if let Track::Video(video) = made
        && let Some(header) = &mut video.header
    {
        header.default_duration = None;
    }

    if let Some(common) = made.common_mut() {
        common.index = 0;
        common.codec_id = Some(read.codec_id.to_owned());
        common.mp4 = None;
    }
}

/// Clears the name of each track of `lowered` that mkvmerge would name
/// after another track of its MP4 file. `probes` holds the probe of each
/// file of `lowered`.
///
/// mkvmerge's MP4 reader keeps the `udta/name` of each track it reads.
/// mkvmerge's MP4 reader gives that name to each later track of the input
/// without a name of its own (`r_qtmp4.cpp:2089-2090`). An empty name on
/// the command line keeps such a track unnamed
pub(super) fn clear_names_mkvmerge_would_borrow(lowered: &mut RemuxSpec, probes: &[MediaInfo]) {
    let mp4_files = (probes.iter().enumerate()).filter(|(_, probe)| probe.container.is_mp4());
    for (file, probe) in mp4_files {
        let named = |t: &TrackSelection| {
            let title = probe
                .track(t.id)
                .and_then(|(_, common)| common.title.as_ref());
            title.is_some()
        };
        let lends_a_name = (lowered.tracks.iter()).any(|t| t.source == file && named(t));
        if !lends_a_name {
            continue;
        }

        for selection in lowered.tracks.iter_mut().filter(|t| t.source == file) {
            if selection.name == Edit::Keep && !named(selection) {
                selection.name = Edit::Clear;
            }
        }
    }
}

/// The tracks of `lowered` that mkvmerge reads from a scratch file, whose
/// tracks in `spec` are MP4 tracks that `tkhd` marks disabled. `probes`
/// holds the probe of each file of `lowered`.
///
/// mkvmerge's copy of an MP4 track carries the mark as its enabled flag
/// (`r_qtmp4.cpp:2173`). The track of a scratch file is enabled. A derived
/// track is a track of its own, and stays enabled
pub(super) fn disabled_in_scratch(
    spec: &RemuxSpec,
    lowered: &RemuxSpec,
    probes: &[MediaInfo],
) -> Vec<TrackRef> {
    let disabled_in_mp4 = |kept: &TrackSelection| {
        let mp4 = probes.get(kept.source).filter(|p| p.container.is_mp4());
        let facts = mp4.and_then(|p| p.track(kept.id)).and_then(|(_, c)| c.mp4);
        !kept.track_ref().is_derived() && facts.is_some_and(|facts| !facts.enabled)
    };
    let from_scratch =
        |read: &TrackSelection| (probes.get(read.source)).is_some_and(|p| !p.container.is_mp4());

    // a selection keeps its place in `lowered`
    (spec.tracks.iter().zip(&lowered.tracks))
        .filter(|(kept, read)| disabled_in_mp4(kept) && from_scratch(read))
        .map(|(_, read)| read.track_ref())
        .collect()
}

/// What is wrong with `written`, the output's track at `position` that
/// mkvmerge read as `codec_id` out of the scratch file of `source`. The
/// CodecID, the codec, the channels, the sample rate and the bit depth are
/// checked. The codec is the source's, of little-endian samples. A value
/// the probe does not know on either side is not checked. The track's
/// length is checked with the copy checks in `verify`.
///
/// remuxkit places the track by its sync, so its start is checked against
/// `placement`. mkvmerge drops the samples a sync moves before 0, and the
/// start of such a track is not checked
pub(super) fn relabelled_check(
    codec_id: &str,
    position: usize,
    source: &AudioTrack,
    written: &AudioTrack,
    placement: Option<&ScratchPlacement>,
) -> Vec<Divergence> {
    let diverged = |field: &str, expected: String, actual: String| Divergence {
        track: Some(position),
        field: field.to_owned(),
        expected,
        actual,
    };
    let written_id = written.common.codec_id.as_deref().unwrap_or("(none)");
    // every other check would only say so again
    if written_id != codec_id {
        return vec![diverged(
            "codec",
            codec_id.to_owned(),
            written_id.to_owned(),
        )];
    }

    let mut out = Vec::new();
    let codec = codec_in_wav(&source.common.codec);
    if written.common.codec != codec {
        out.push(diverged(
            "codec",
            codec.to_owned(),
            written.common.codec.clone(),
        ));
    }

    let values = [
        ("channels", source.channels, written.channels),
        ("sample rate", source.sample_rate, written.sample_rate),
        (
            "bit depth",
            source.bit_depth.map(u32::from),
            written.bit_depth.map(u32::from),
        ),
    ];
    for (field, expected, actual) in values {
        if let (Some(expected), Some(actual)) = (expected, actual)
            && expected != actual
        {
            out.push(diverged(field, expected.to_string(), actual.to_string()));
        }
    }

    if let Some(placement) = placement.filter(|p| p.start_secs >= 0.0)
        && let Some(actual) = written.common.start_secs
    {
        let (in_source, in_output) = placement.video_starts;
        let expected = placement.start_secs - in_source;
        let actual = actual - in_output;
        if (actual - expected).abs() > SCRATCH_START_SLACK_SECS {
            out.push(diverged(
                "start",
                format!("{expected:.3} s"),
                format!("{actual:.3} s"),
            ));
        }
    }

    out
}

/// What is wrong with `written`, the output's video track at `position`
/// that mkvmerge read as `codec_id` out of the Matroska file of `source`.
/// The CodecID and the Dolby Vision the output's record or RPUs name are
/// checked. So is each element of the source's header, its colour. The
/// frames are counted with the copy checks in `verify`
pub(super) fn relabelled_video_check(
    codec_id: &str,
    position: usize,
    source: &VideoTrack,
    written: &VideoTrack,
) -> Vec<Divergence> {
    let diverged = |field: &str, expected: String, actual: String| Divergence {
        track: Some(position),
        field: field.to_owned(),
        expected,
        actual,
    };
    let written_id = written.common.codec_id.as_deref().unwrap_or("(none)");
    if written_id != codec_id {
        return vec![diverged(
            "codec",
            codec_id.to_owned(),
            written_id.to_owned(),
        )];
    }

    let named = |hdr: HdrFormat| match hdr {
        HdrFormat::DolbyVision(profile) => changes::profile(profile),
        other => other.to_string(),
    };
    let mut out = Vec::new();
    let dolby_vision = matches!(source.hdr, HdrFormat::DolbyVision(_));
    if dolby_vision && written.hdr != source.hdr {
        let (expected, actual) = (named(source.hdr), named(written.hdr));
        out.push(diverged("Dolby Vision", expected, actual));
    }

    let (expected, found) = (source.header.as_ref(), written.header.as_ref());
    out.extend(header_check(position, expected, found, &[]));

    out
}

/// A divergence when `written`, the output's track at `position`, holds
/// mkvmerge's passthrough of a QuickTime sample entry that the plan did not
/// warn of. `track` is its track in `spec`, of file `probe`. The plan warns
/// of a track mkvmerge passes through from its MP4 (`left_mislabelled`). A
/// copy of a source track of that CodecID passes too
pub(super) fn passed_through_check(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
    position: usize,
    written: &TrackCommon,
) -> Option<Divergence> {
    let written_id = written.codec_id.as_deref()?;
    let (_, source) = probe.track(track.id)?;
    let warned = left_mislabelled(spec, probe, track)
        .and_then(MkvmergeMislabel::passthrough_codec_id)
        .is_some_and(|warned| warned == written_id);
    let passed_through = QUICKTIME_CODEC_IDS.contains(&written_id);
    if !passed_through || warned || source.codec_id.as_deref() == Some(written_id) {
        return None;
    }

    // without a CodecID of its own the source has ffprobe's codec
    let expected = (source.codec_id.clone()).unwrap_or_else(|| source.codec.clone());
    Some(Divergence {
        track: Some(position),
        field: "codec".to_owned(),
        expected,
        actual: written_id.to_owned(),
    })
}
