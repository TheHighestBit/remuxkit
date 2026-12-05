use std::fmt;

use muxkit::encoding::unread_encoding;

use crate::backends::ffmpeg::whole_mastering_display;
use crate::backends::mkvmerge::nearest_signed_millis;
use crate::cover::is_cover_name;
use crate::mp4::SampleCountMismatch;
use crate::ops::extract::{
    extraction_refusal, moved_by_ffprobe_starts, mp4_extraction_delay_nanos,
};
use crate::ops::mkvmerge_mislabels::{
    left_mislabelled, left_out_by_mkvmerge, placed_by_ffprobe_starts,
};
use crate::ops::mux;
use crate::ops::piped_subtitles::texts_read_as_windows_1252;
use crate::ops::source_of_encode::source_of_encode;
use crate::plan::PlanContext;
use crate::probe::display::format_duration;
use crate::probe::{
    ContainerInfo, DvProfile, HdrFormat, MediaInfo, MkvmergeMislabel, Mp4Refusal, SpatialAudio,
    TrackEncoding, TrackKind, UnreadByMkvmerge, VideoTrack,
};
use crate::spec::{
    AudioCodec, AudioIntents, DvTarget, ExtractRef, Extraction, Hdr10Plus, Intents, RemuxSpec,
    RpuSource, SpecError, TrackRef, TrackSelection, VideoCodec, VideoIntents, attachment_name,
    bakes_fel, carries_hdr10plus, carries_rpu, container_refuses_encode,
    encode_carries_dynamic_metadata, fel_expands_brightness, has_dolby_vision, has_hdr10plus,
    ipt_picture, mp4_carry_refusal, unread_hdr10plus_version,
};

/// How far a borrowed track's length may stray from the input's before it
/// looks like another cut, or the wrong file
pub const DURATION_TOLERANCE_SECS: f64 = 5.0;

/// Something about the output worth a look; never blocks the job
#[derive(Debug, Clone, PartialEq)]
pub enum Warning {
    /// A borrowed video or audio track's length disagrees with the input's
    DurationGap {
        track: TrackRef,
        kind: TrackKind,
        secs: f64,
        input_secs: f64,
    },
    /// The input has a default audio track, and no kept audio track is the
    /// default
    NoDefaultAudio,
    /// A kept image attachment without one of the reserved cover names.
    /// Almost certainly not what the user intended.
    CoverNaming { id: u64, filename: String },
    /// Input has an attachment that is also being attached to the output
    /// under the same name
    NameClash { id: u64, filename: String },
    /// A lossy audio track encoded to a lossy codec, which lowers its
    /// quality further; `from` is its codec as ffprobe names it
    LossyAgain {
        track: TrackRef,
        from: String,
        to: AudioCodec,
    },
    /// An Atmos or DTS:X track encoded: ffmpeg decodes its channels and
    /// leaves the objects behind
    SpatialLost {
        track: TrackRef,
        spatial: SpatialAudio,
        to: AudioCodec,
    },
    /// An audio track with more channels than the encoder writes, which
    /// the encode mixes down to fit
    Downmixed {
        track: TrackRef,
        channels: u32,
        to: AudioCodec,
    },
    /// An AC-3 or E-AC-3 track that tells a receiver to play it quieter,
    /// encoded to a codec that cannot carry that information
    DialnormLost {
        track: TrackRef,
        dialnorm: i8,
        to: AudioCodec,
    },
    /// A video track whose Dolby Vision or HDR10+ the output leaves out.
    /// An encode may not carry them across. A WebM file holds no Dolby
    /// Vision record
    DynamicMetadataLost {
        track: TrackRef,
        lost: DynamicMetadata,
        cause: MetadataLossCause,
    },
    /// An AV1 track given HDR10+ but no mastering display: an encode to
    /// AV1, or a JSON written into an AV1 track. HDR10+ AV1 2.1 asks for
    /// one, in a paragraph that AOM's open issues question
    Av1Hdr10PlusWithoutMasteringDisplay { track: TrackRef },
    /// A profile 7 track written without its FEL. The FEL makes the picture
    /// brighter than the base layer
    BrighterFelDropped { track: TrackRef },
    /// A P5 or P10.0 track written without its Dolby Vision. Its picture is
    /// IPT, which shows in wrong colours without it. `picture` is the
    /// track's profile
    IptPictureLosesDolbyVision { track: TrackRef, picture: DvProfile },
    /// A kept track of a Matroska file whose frames are stored under an
    /// encoding remuxkit's reader does not undo, in a file its muxer
    /// writes. The output holds the track as it is stored, where every
    /// other track comes out plain. `encoding` is what the reader says of
    /// it: `is compressed with bzlib`
    KeptEncoded {
        track: TrackRef,
        kind: TrackKind,
        encoding: String,
    },
    /// A kept track of an MP4 file that mkvmerge does not read, and leaves
    /// out of the output (`left_out_by_mkvmerge`). `unread` is what the
    /// track holds
    Mp4TrackLeftOut {
        track: TrackRef,
        kind: TrackKind,
        unread: UnreadByMkvmerge,
    },
    /// A kept track of an MP4 file whose sample tables disagree on its
    /// sample count. mkvmerge drops the samples past the durations
    /// (`r_qtmp4.cpp:2642-2646`)
    Mp4TablesDisagree {
        track: TrackRef,
        kind: TrackKind,
        counts: SampleCountMismatch,
    },
    /// A track of an MP4 file that remuxkit's MP4 reader does not serve for
    /// its extraction. `refusal` says why
    Mp4ExtractionRefused {
        track: TrackRef,
        kind: TrackKind,
        refusal: Mp4Refusal,
    },
    /// An extracted track of an MP4 file, into a file that holds times. The
    /// times move by ffprobe's starts of the file's tracks, since
    /// remuxkit's MP4 reader does not time one of them. mkvmerge moves the
    /// output's tracks by its own starts, which can differ
    Mp4ExtractionMovedByFfprobe { track: TrackRef, kind: TrackKind },
    /// An extracted track of an MP4 file whose file holds times. The file
    /// starts the track `millis` later than the output's tracks start
    /// theirs (`mp4_extraction_delay_nanos`)
    Mp4ExtractionDelayed {
        track: TrackRef,
        kind: TrackKind,
        millis: i64,
    },
    /// A kept track of an MP4 file that mkvmerge writes under a CodecID or
    /// a byte order its samples do not have. remuxkit's MP4 reader does not
    /// write the track for mkvmerge. `mislabel` is how mkvmerge writes it
    Mp4TrackMislabelled {
        track: TrackRef,
        kind: TrackKind,
        mislabel: MkvmergeMislabel,
    },
    /// A kept track of an MP4 file that mkvmerge reads from a scratch file
    /// of remuxkit's MP4 reader: a relabelled, converted or baked track.
    /// The track is placed by ffprobe's starts of the file's tracks, since
    /// the reader does not time one of them. mkvmerge would place its own
    /// copy by its own starts, which can differ
    Mp4TrackPlacedByFfprobe { track: TrackRef, kind: TrackKind },
    /// A kept track of a file of text subtitles whose text is neither
    /// UTF-16 behind its byte order mark nor valid UTF-8. remuxkit's muxer
    /// reads it as Windows-1252
    TextReadAsWindows1252 { track: TrackRef },
}

/// Why an encode leaves a track's dynamic HDR metadata behind
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataLossCause {
    /// The pass reads the metadata only out of an HEVC or AV1 track of a
    /// Matroska or an MP4 file
    UnreadSource,
    /// remuxkit's MP4 reader does not serve the track for the carry. The
    /// refusal says why
    Mp4CarryRefused(Mp4Refusal),
    /// The output is a WebM file, which holds no Dolby Vision record. An
    /// encode leaves the track's own RPUs out of it too
    Webm,
    /// The output is a WebM file, and the track's encode is extracted beside
    /// it. The encode is carried once, so its extraction leaves the track's
    /// own RPUs out too
    WebmAndItsExtraction,
    /// The track's HDR10+ is at this application version. The pass finds
    /// version 1 alone
    Hdr10PlusVersion(u8),
}

/// The dynamic HDR metadata a video track has
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicMetadata {
    pub dolby_vision: bool,
    /// Whether its Dolby Vision is profile 7, which has an enhancement
    /// layer
    pub enhancement_layer: bool,
    pub hdr10plus: bool,
}

impl DynamicMetadata {
    /// What the track has, in the order a warning names them
    fn names(self) -> Vec<&'static str> {
        let has = [
            (self.dolby_vision, "Dolby Vision"),
            (self.enhancement_layer, "enhancement layer"),
            (self.hdr10plus, "HDR10+"),
        ];

        (has.into_iter())
            .filter_map(|(present, name)| present.then_some(name))
            .collect()
    }
}

impl Warning {
    /// The track the warning is about
    pub fn track(&self) -> Option<TrackRef> {
        match self {
            Warning::DurationGap { track, .. }
            | Warning::LossyAgain { track, .. }
            | Warning::SpatialLost { track, .. }
            | Warning::Downmixed { track, .. }
            | Warning::DialnormLost { track, .. }
            | Warning::DynamicMetadataLost { track, .. }
            | Warning::Av1Hdr10PlusWithoutMasteringDisplay { track }
            | Warning::BrighterFelDropped { track }
            | Warning::IptPictureLosesDolbyVision { track, .. }
            | Warning::KeptEncoded { track, .. }
            | Warning::Mp4TrackLeftOut { track, .. }
            | Warning::Mp4TablesDisagree { track, .. }
            | Warning::Mp4ExtractionRefused { track, .. }
            | Warning::Mp4ExtractionMovedByFfprobe { track, .. }
            | Warning::Mp4ExtractionDelayed { track, .. }
            | Warning::Mp4TrackMislabelled { track, .. }
            | Warning::Mp4TrackPlacedByFfprobe { track, .. }
            | Warning::TextReadAsWindows1252 { track } => Some(*track),
            Warning::CoverNaming { .. } | Warning::NameClash { .. } | Warning::NoDefaultAudio => {
                None
            }
        }
    }

    /// The input attachment the warning is about
    pub fn attachment(&self) -> Option<u64> {
        match self {
            Warning::DurationGap { .. }
            | Warning::LossyAgain { .. }
            | Warning::SpatialLost { .. }
            | Warning::Downmixed { .. }
            | Warning::DialnormLost { .. }
            | Warning::DynamicMetadataLost { .. }
            | Warning::Av1Hdr10PlusWithoutMasteringDisplay { .. }
            | Warning::BrighterFelDropped { .. }
            | Warning::IptPictureLosesDolbyVision { .. }
            | Warning::KeptEncoded { .. }
            | Warning::Mp4TrackLeftOut { .. }
            | Warning::Mp4TablesDisagree { .. }
            | Warning::Mp4ExtractionRefused { .. }
            | Warning::Mp4ExtractionMovedByFfprobe { .. }
            | Warning::Mp4ExtractionDelayed { .. }
            | Warning::Mp4TrackMislabelled { .. }
            | Warning::Mp4TrackPlacedByFfprobe { .. }
            | Warning::TextReadAsWindows1252 { .. }
            | Warning::NoDefaultAudio => None,
            Warning::CoverNaming { id, .. } | Warning::NameClash { id, .. } => Some(*id),
        }
    }

    /// The warning without its subject
    pub fn detail(&self) -> String {
        match self {
            Warning::DurationGap {
                secs, input_secs, ..
            } => format!(
                "runs {}, the input {}",
                format_duration(*secs),
                format_duration(*input_secs)
            ),
            Warning::NoDefaultAudio => {
                "no kept track is the default, so a player picks one by its own rule".to_owned()
            }
            Warning::KeptEncoded { encoding, .. } => {
                format!("{encoding}, which remuxkit does not undo: the output holds it as it is stored")
            }
            Warning::CoverNaming { .. } => {
                "not named cover.* or cover_land.*: players will not show it as cover art"
                    .to_owned()
            }
            Warning::NameClash { .. } => {
                "attached again under this name: the output carries both, or one when the files are the same".to_owned()
            }
            // both codecs in ffprobe's names
            Warning::LossyAgain { from, to, .. } => format!(
                "is already lossy {from}: encoding it to {} lowers its quality further",
                to.probe_name()
            ),
            Warning::SpatialLost { spatial, to, .. } => {
                let spatial = match spatial {
                    SpatialAudio::Atmos { .. } => "Dolby Atmos",
                    SpatialAudio::DtsX => "DTS:X",
                    SpatialAudio::None => "spatial audio",
                };
                format!(
                    "carries {spatial}: encoding it to {} drops the objects",
                    to.probe_name()
                )
            }
            Warning::Downmixed { channels, to, .. } => format!(
                "has {channels} channels: encoding it to {} downmixes it to {}",
                to.probe_name(),
                to.max_channels()
            ),
            Warning::DialnormLost { dialnorm, to, .. } => format!(
                "has a dialnorm of {dialnorm} dB: encoding it to {} plays it {} dB louder on a receiver that applies dialnorm",
                to.probe_name(),
                i16::from(*dialnorm) + 31
            ),
            Warning::DynamicMetadataLost { lost, cause, .. } => {
                let names = lost.names();
                let list = match &names[..] {
                    [rest @ .., last] if !rest.is_empty() => {
                        format!("{} and {last}", rest.join(", "))
                    }
                    _ => names.concat(),
                };
                let them = if names.len() == 1 { "it" } else { "them" };
                let webm = "a WebM file holds no Dolby Vision record";
                let (beside, reason) = match cause {
                    MetadataLossCause::UnreadSource => (
                        "",
                        format!(
                            "an encode carries {them} only from an HEVC or AV1 track of a Matroska or an MP4 file"
                        ),
                    ),
                    MetadataLossCause::Mp4CarryRefused(refusal) => {
                        (" across the encode", refusal.to_string())
                    }
                    MetadataLossCause::Webm => ("", webm.to_owned()),
                    MetadataLossCause::WebmAndItsExtraction => (
                        ", in its extraction too",
                        format!("{webm}, and the two share one encode"),
                    ),
                    MetadataLossCause::Hdr10PlusVersion(version) => (
                        "",
                        format!("it is at application version {version}, and only version 1 is read"),
                    ),
                };

                format!("loses its {list}{beside}: {reason}")
            }
            Warning::Av1Hdr10PlusWithoutMasteringDisplay { .. } => {
                "writes HDR10+ into AV1 without a mastering display, which HDR10+ in AV1 asks for"
                    .to_owned()
            }
            Warning::BrighterFelDropped { .. } => {
                "loses its FEL, which carries extra brightness information".to_owned()
            }
            Warning::IptPictureLosesDolbyVision { picture, .. } => format!(
                "loses its Dolby Vision: its {} picture is IPT, which shows in wrong colours without it",
                crate::changes::profile(*picture)
            ),
            Warning::Mp4TrackLeftOut { unread, .. } => {
                format!("is {unread}, which mkvmerge leaves out of the output")
            }
            Warning::Mp4TablesDisagree { counts, .. } => {
                format!("has sample tables that disagree: {counts}")
            }
            Warning::Mp4ExtractionRefused { refusal, .. } => {
                format!("cannot be extracted: {refusal}")
            }
            Warning::Mp4ExtractionMovedByFfprobe { .. } => {
                "is extracted with times moved by ffprobe's starts, which can differ from mkvmerge's: remuxkit's MP4 reader does not time every track of the file".to_owned()
            }
            Warning::Mp4ExtractionDelayed { millis, .. } => format!(
                "is extracted {millis} ms later than the output's tracks: its file starts at 0 to keep its first frames"
            ),
            Warning::Mp4TrackMislabelled { mislabel, .. } => format!(
                "is written by mkvmerge as {mislabel}, which players do not decode right. An encode reads it through ffmpeg instead"
            ),
            Warning::Mp4TrackPlacedByFfprobe { .. } => {
                "is placed by ffprobe's starts, which can differ from mkvmerge's: remuxkit's MP4 reader does not time every track of the file".to_owned()
            }
            Warning::TextReadAsWindows1252 { .. } => {
                "is not UTF-8 text: read as Windows-1252".to_owned()
            }
        }
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::DurationGap { track, kind, .. }
            | Warning::KeptEncoded { track, kind, .. }
            | Warning::Mp4TrackLeftOut { track, kind, .. }
            | Warning::Mp4TablesDisagree { track, kind, .. }
            | Warning::Mp4ExtractionRefused { track, kind, .. }
            | Warning::Mp4ExtractionMovedByFfprobe { track, kind }
            | Warning::Mp4ExtractionDelayed { track, kind, .. }
            | Warning::Mp4TrackMislabelled { track, kind, .. }
            | Warning::Mp4TrackPlacedByFfprobe { track, kind } => {
                write!(f, "{kind} #{track} {}", self.detail())
            }
            Warning::NoDefaultAudio => write!(f, "{}: {}", TrackKind::Audio, self.detail()),
            Warning::CoverNaming { id, filename } | Warning::NameClash { id, filename } => {
                write!(f, "attachment #{id} · {filename} {}", self.detail())
            }
            Warning::LossyAgain { track, .. }
            | Warning::SpatialLost { track, .. }
            | Warning::Downmixed { track, .. }
            | Warning::DialnormLost { track, .. } => {
                write!(f, "{} #{track} {}", TrackKind::Audio, self.detail())
            }
            Warning::DynamicMetadataLost { track, .. }
            | Warning::Av1Hdr10PlusWithoutMasteringDisplay { track }
            | Warning::BrighterFelDropped { track }
            | Warning::IptPictureLosesDolbyVision { track, .. } => {
                write!(f, "{} #{track} {}", TrackKind::Video, self.detail())
            }
            Warning::TextReadAsWindows1252 { track } => {
                write!(f, "{} #{track} {}", TrackKind::Subtitle, self.detail())
            }
        }
    }
}

/// All the warnings a spec produces
pub fn warnings(spec: &RemuxSpec, context: &PlanContext) -> Vec<Warning> {
    let context = &*crate::ops::as_the_mux_feeds(spec, context);
    let probes = &context.sources;
    let mut out = duration_gaps(spec, probes);
    out.extend(encode_losses(spec, probes));
    out.extend(dynamic_metadata_losses(spec, probes));
    out.extend(av1_hdr10plus_without_mastering_display(spec, probes));
    out.extend(brighter_fel_drops(spec, probes));
    out.extend(ipt_pictures_losing_dolby_vision(spec, probes));
    out.extend(mp4_extractions_refused(spec, probes));
    out.extend(mp4_extractions_moved_by_ffprobe(spec, probes));
    out.extend(mp4_extractions_delayed(spec, context));
    // the attachment set only matters where a container is written
    if spec.destination.writes_container() {
        out.extend(no_default_audio(spec, probes));
        out.extend(cover_naming(spec, probes));
        out.extend(name_clashes(spec, probes));
        out.extend(tracks_kept_encoded(spec, probes));
        out.extend(mp4_tracks_made_less(spec, probes));
        out.extend(mp4_tracks_left_mislabelled(spec, probes));
        out.extend(mp4_scratch_tracks_placed_by_ffprobe(spec, probes));
        out.extend(texts_read_as_windows_1252(spec, probes));
    }

    out
}

/// The kept tracks that remuxkit's muxer writes as they are stored, since
/// its reader does not undo their encoding. It warns of the muxer's files
/// alone. What mkvmerge makes of such a track in the files it still writes
/// is its own: v100 leaves a bzlib track out. The output holds the encode
/// of an encoded track
fn tracks_kept_encoded(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    if !mux::muxes(spec, probes) {
        return Vec::new();
    }

    let as_stored = |selection: &&TrackSelection| {
        let intents = spec.transform(selection.track_ref());
        intents.and_then(Intents::encode).is_none()
    };
    let kept = spec
        .tracks
        .iter()
        .filter(as_stored)
        .filter_map(|selection| {
            let (kind, common) = probes.get(selection.source)?.track(selection.id)?;
            let unread = |e: &TrackEncoding| unread_encoding(e.kind, e.algorithm);

            Some(Warning::KeptEncoded {
                track: selection.track_ref(),
                kind,
                encoding: common.content_encodings.iter().find_map(unread)?,
            })
        });

    kept.collect()
}

/// The kept tracks of MP4 files that the output holds less of: a track
/// mkvmerge does not read, which it leaves out of a file it writes, and a
/// track whose sample tables disagree
fn mp4_tracks_made_less(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let muxed = mux::muxes(spec, probes);
    let mut out = Vec::new();
    for track in spec.tracks.iter().map(TrackSelection::track_ref) {
        // a derived track is the encode's
        let Some(probe) = probes.get(track.source).filter(|_| !track.is_derived()) else {
            continue;
        };
        let Some((kind, common)) = probe.track(track.id) else {
            continue;
        };
        let Some(facts) = common.mp4 else {
            continue;
        };

        if let Some(unread) = facts.unread_by_mkvmerge
            && !muxed
            && left_out_by_mkvmerge(spec, probe, track)
        {
            out.push(Warning::Mp4TrackLeftOut {
                track,
                kind,
                unread,
            });
        }
        if let Some(counts) = facts.table_mismatch {
            out.push(Warning::Mp4TablesDisagree {
                track,
                kind,
                counts,
            });
        }
    }

    out
}

/// The kept tracks of MP4 files that mkvmerge writes mislabelled, from its
/// own read of the file, where mkvmerge writes the output
fn mp4_tracks_left_mislabelled(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    if mux::muxes(spec, probes) {
        return Vec::new();
    }

    (spec.tracks.iter().map(TrackSelection::track_ref))
        .filter_map(|track| {
            let probe = probes.get(track.source)?;
            let (kind, _) = probe.track(track.id)?;
            let mislabel = left_mislabelled(spec, probe, track)?;

            Some(Warning::Mp4TrackMislabelled {
                track,
                kind,
                mislabel,
            })
        })
        .collect()
}

/// The kept tracks of MP4 files that mkvmerge reads from scratch files,
/// placed by ffprobe's starts. remuxkit's muxer reads no scratch file
fn mp4_scratch_tracks_placed_by_ffprobe(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    if mux::muxes(spec, probes) {
        return Vec::new();
    }

    (spec.tracks.iter().map(TrackSelection::track_ref))
        .filter_map(|track| {
            let probe = probes.get(track.source)?;
            let (kind, _) = probe.track(track.id)?;
            placed_by_ffprobe_starts(spec, probe, track)
                .then_some(Warning::Mp4TrackPlacedByFfprobe { track, kind })
        })
        .collect()
}

/// The tracks of MP4 files whose extraction remuxkit's MP4 reader refuses.
/// ffmpeg reads an encoded track for its extraction, so the reader's
/// answer does not count for it. A file the reader does not read has its
/// reason shown once, and none of its tracks is named. A kept track that
/// mkvmerge leaves out of a file it writes is named by that warning, which
/// says what the track holds
fn mp4_extractions_refused(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let muxed = mux::muxes(spec, probes);
    let mut out = Vec::new();
    for (source, probe) in probes.iter().enumerate() {
        for (kind, common) in probe.selectable() {
            let track = TrackRef::new(source, u64::from(common.index));
            let refused = extraction_refusal(spec, probe, track, common);
            let Some(SpecError::ExtractMp4Refused { refusal, .. }) = refused else {
                continue;
            };
            let left_out = !muxed && left_out_by_mkvmerge(spec, probe, track);
            // the file's own note says so of every track
            let of_the_file = matches!(refusal, Mp4Refusal::FileUnread | Mp4Refusal::Fragmented);
            if of_the_file || left_out {
                continue;
            }

            out.push(Warning::Mp4ExtractionRefused {
                track,
                kind,
                refusal,
            });
        }
    }

    out
}

/// The tracks `spec` extracts as files of their own
fn extracted_tracks(spec: &RemuxSpec) -> impl Iterator<Item = TrackRef> + '_ {
    spec.extracts.iter().filter_map(|e| match e {
        Extraction::Track { track, .. } => Some(*track),
        _ => None,
    })
}

/// The extracted tracks of MP4 files whose files hold times moved by
/// ffprobe's starts
fn mp4_extractions_moved_by_ffprobe(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    extracted_tracks(spec)
        .filter_map(|track| {
            let probe = probes.get(track.source)?;
            let (kind, common) = probe.track(track.id)?;
            moved_by_ffprobe_starts(spec, probe, track, common)
                .then_some(Warning::Mp4ExtractionMovedByFfprobe { track, kind })
        })
        .collect()
}

/// The extracted tracks of MP4 files whose files start them later than the
/// output's tracks start, to keep their first frames. `context` holds the
/// probe of each source
fn mp4_extractions_delayed(spec: &RemuxSpec, context: &PlanContext) -> Vec<Warning> {
    extracted_tracks(spec)
        .filter_map(|track| {
            let (kind, _) = context.sources.get(track.source)?.track(track.id)?;
            let delay = mp4_extraction_delay_nanos(spec, context, track)?;
            // a delay below half a millisecond shows as none
            let millis = nearest_signed_millis(delay);

            (millis > 0).then_some(Warning::Mp4ExtractionDelayed {
                track,
                kind,
                millis,
            })
        })
        .collect()
}

/// The input's default audio track is not kept, and no other kept audio
/// track is made the default
fn no_default_audio(spec: &RemuxSpec, probes: &[MediaInfo]) -> Option<Warning> {
    let had = probes.first().is_some_and(|input| {
        (input.selectable()).any(|(kind, common)| kind == TrackKind::Audio && common.default)
    });
    let audio: Vec<_> = (spec.tracks.iter())
        .filter(|t| t.kind == TrackKind::Audio)
        .collect();
    let none = !audio.is_empty() && !audio.iter().any(|t| t.is_default(probes));

    (had && none).then_some(Warning::NoDefaultAudio)
}

/// A borrowed video or audio track's length disagrees with the input's length.
fn duration_gaps(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let Some(input_secs) = probes.first().and_then(|p| p.container.duration_secs) else {
        return Vec::new();
    };

    spec.tracks
        .iter()
        .filter(|t| t.source != 0 && matches!(t.kind, TrackKind::Video | TrackKind::Audio))
        .filter_map(|t| {
            let probe = probes.get(t.source)?;
            let (_, common) = probe.track(t.id)?;
            // a bare stream's length is its file's
            let secs = common.duration_secs.or(probe.container.duration_secs)?;

            ((secs - input_secs).abs() > DURATION_TOLERANCE_SECS).then(|| Warning::DurationGap {
                track: t.track_ref(),
                kind: t.kind,
                secs,
                input_secs,
            })
        })
        .collect()
}

/// What each audio encode loses: another generation of a lossy track, the
/// objects of a spatial one, the channels past what the encoder writes, or
/// the level a receiver plays it at
fn encode_losses(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for t in &spec.transforms {
        let Intents::Audio(AudioIntents {
            encode: Some(encode),
            ..
        }) = t.intents
        else {
            continue;
        };
        let Some(audio) = probes.get(t.track.source).and_then(|p| p.audio(t.track.id)) else {
            continue;
        };

        if !audio.is_lossless() && !encode.codec.is_lossless() {
            out.push(Warning::LossyAgain {
                track: t.track,
                from: audio.common.codec.clone(),
                to: encode.codec,
            });
        }
        if audio.spatial != SpatialAudio::None {
            out.push(Warning::SpatialLost {
                track: t.track,
                spatial: audio.spatial.clone(),
                to: encode.codec,
            });
        }
        if let (None, Some(_), Some(channels)) = (
            encode.downmix,
            encode.downmix_for(audio.channels),
            audio.channels,
        ) {
            out.push(Warning::Downmixed {
                track: t.track,
                channels,
                to: encode.codec,
            });
        }
        // AC-3 and E-AC-3 are written with the source's dialnorm
        let carried = matches!(encode.codec, AudioCodec::Eac3 | AudioCodec::Ac3);
        if let Some(dialnorm) = audio.dialnorm.filter(|level| (-30..=-1).contains(level))
            && !carried
        {
            out.push(Warning::DialnormLost {
                track: t.track,
                dialnorm,
                to: encode.codec,
            });
        }
    }

    out
}

/// The Dolby Vision and the HDR10+ each video track the output keeps or
/// encodes leaves behind. The pass carries them across an encode only from
/// an HEVC or AV1 track of a Matroska file, or of an MP4 file that
/// remuxkit's MP4 reader serves for the carry. The warning of an MP4 track
/// names the reader's refusal. The track's HDR format and its first frame
/// say what it has. A WebM file holds no Dolby Vision record, so an
/// encode leaves the track's own RPUs out of one,
/// and out of the encode's extraction beside it. Validation refuses a copy
/// with Dolby Vision into one. An encode carries the track's own HDR10+
/// only at version 1. A Dolby Vision intent stops the WebM loss, and an
/// HDR10+ intent stops the version loss. An IPT picture's own warning
/// names the loss of its Dolby Vision
fn dynamic_metadata_losses(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for track in kept_or_transformed(spec) {
        let Some(probe) = probes.get(track.source) else {
            continue;
        };
        let Some(video) = probe.video(track.id) else {
            continue;
        };
        let set = spec.transform(track).and_then(Intents::video);
        // a copy keeps the track's metadata
        let Some(encode) = set.and_then(|set| set.encode) else {
            continue;
        };

        // validation refuses an encode of a file whose video takes none
        if container_refuses_encode(set, &probe.container) {
            continue;
        }

        let profile = video.hdr.dolby_vision_profile();
        let ipt_warned =
            ipt_picture_losing_dolby_vision(spec, track, set, video, &probe.container).is_some();
        let has = DynamicMetadata {
            dolby_vision: has_dolby_vision(video) && !ipt_warned,
            enhancement_layer: profile == Some(DvProfile::P7)
                || video.rpu.is_some_and(|rpu| rpu.profile == 7),
            hdr10plus: video.hdr == HdrFormat::Hdr10Plus || has_hdr10plus(video),
        };
        let mut warn = |lost: DynamicMetadata, cause| {
            out.push(Warning::DynamicMetadataLost { track, lost, cause });
        };
        if !encode_carries_dynamic_metadata(video, set, &probe.container) {
            let cause = match mp4_carry_refusal(video, set, &probe.container) {
                Some(refusal) => MetadataLossCause::Mp4CarryRefused(refusal),
                None => MetadataLossCause::UnreadSource,
            };
            // a removal the set asks for is no loss
            let removes_rpus = (set.and_then(|set| set.dolby_vision.as_ref()))
                .is_some_and(|dv| dv.target == DvTarget::Removed);
            let drops_hdr10plus = set.is_some_and(|set| set.hdr10plus == Some(Hdr10Plus::Drop));
            let lost = DynamicMetadata {
                dolby_vision: has.dolby_vision && !removes_rpus,
                enhancement_layer: has.enhancement_layer && !removes_rpus,
                hdr10plus: has.hdr10plus && !drops_hdr10plus,
            };
            if lost.dolby_vision || lost.hdr10plus {
                warn(lost, cause);
            }
            continue;
        }

        let dolby_vision_intent = set.and_then(|set| set.dolby_vision.as_ref());
        let into_webm = spec.keeps_in_webm(track);
        if has.dolby_vision && into_webm && dolby_vision_intent.is_none() {
            // a bake keeps the picture the enhancement layer composes
            let baked = bakes_fel(encode, video, &probe.container);
            let rpus = DynamicMetadata {
                hdr10plus: false,
                enhancement_layer: has.enhancement_layer && !baked,
                ..has
            };
            let extracted = (spec.extracts.iter()).any(|e| e.subject() == ExtractRef::Track(track));
            let cause = match extracted {
                true => MetadataLossCause::WebmAndItsExtraction,
                false => MetadataLossCause::Webm,
            };
            warn(rpus, cause);
        }

        let hdr10plus_intent = set.and_then(|set| set.hdr10plus.as_ref());
        if hdr10plus_intent.is_none()
            && let Some(version) = unread_hdr10plus_version(video)
        {
            let hdr10plus = DynamicMetadata {
                dolby_vision: false,
                enhancement_layer: false,
                ..has
            };
            warn(hdr10plus, MetadataLossCause::Hdr10PlusVersion(version));
        }
    }

    out
}

/// The AV1 tracks given HDR10+ in a stream without a mastering display:
/// the AV1 encodes that carry HDR10+, and the AV1 tracks a JSON or a
/// measurement is written into. Such a track is kept, or extracted as a
/// file of its own. An encode writes the display that ffmpeg hands its
/// encoder whole.
/// An encode also writes a display from the L6 of the RPUs it carries,
/// SVT-AV1 as an option and a GPU's encode through a pass. A bake writes
/// the composed picture's display. A track without an encode keeps its own
/// mastering display
fn av1_hdr10plus_without_mastering_display(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for t in &spec.transforms {
        let Some(set) = t.intents.video() else {
            continue;
        };
        let Some(probe) = probes.get(t.track.source) else {
            continue;
        };
        let Some(video) = probe.video(t.track.id) else {
            continue;
        };

        let hdr10plus_into_av1 = match set.encode {
            Some(encode) => {
                encode.codec == VideoCodec::Av1
                    && carries_hdr10plus(video, Some(set), &probe.container)
            }
            // the track's own HDR10+ stays as it was without an encode. An
            // extraction of the metadata alone writes no stream
            None => {
                VideoCodec::of(video) == Some(VideoCodec::Av1)
                    && matches!(
                        set.hdr10plus,
                        Some(Hdr10Plus::File(_) | Hdr10Plus::Measured)
                    )
                    && spec.writes_stream(t.track)
            }
        };
        let into_webm = spec.keeps_in_webm(t.track);
        let encoded_from = source_of_encode(&t.intents, video, &probe.container, into_webm);
        let display = (encoded_from.static_values()).and_then(whole_mastering_display);
        if hdr10plus_into_av1 && display.is_none() {
            out.push(Warning::Av1Hdr10PlusWithoutMasteringDisplay { track: t.track });
        }
    }

    out
}

/// The FELs the spec leaves out of the output where each makes its
/// track's picture brighter. A conversion to 8.1 or to a MEL leaves the
/// FEL out. RPUs that are not the track's own leave it out too. So does an
/// encode that does not bake it. An encode of frames that hold no
/// enhancement layer has no FEL to leave out
fn brighter_fel_drops(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for t in &spec.transforms {
        let Some(set) = t.intents.video() else {
            continue;
        };
        let Some(dolby_vision) = &set.dolby_vision else {
            continue;
        };
        let Some(probe) = probes.get(t.track.source) else {
            continue;
        };
        let Some(video) = probe.video(t.track.id) else {
            continue;
        };
        let loses_no_fel = |encode| {
            bakes_fel(encode, video, &probe.container) || video.rpu.is_none_or(|rpu| !rpu.el_units)
        };
        if set.encode.is_some_and(loses_no_fel) || !fel_expands_brightness(video) {
            continue;
        }

        let dropped = match dolby_vision.target {
            DvTarget::Profile81 | DvTarget::Profile81Mapped | DvTarget::Mel => true,
            DvTarget::Keep => dolby_vision.source != RpuSource::Track,
            DvTarget::Profile84 | DvTarget::Removed => false,
        };
        if dropped {
            out.push(Warning::BrighterFelDropped { track: t.track });
        }
    }

    out
}

/// The P5 and P10.0 tracks the spec writes without their Dolby Vision
fn ipt_pictures_losing_dolby_vision(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let mut out = Vec::new();
    for track in kept_or_transformed(spec) {
        let Some(probe) = probes.get(track.source) else {
            continue;
        };
        let Some(video) = probe.video(track.id) else {
            continue;
        };
        let set = spec.transform(track).and_then(Intents::video);
        if let Some(picture) =
            ipt_picture_losing_dolby_vision(spec, track, set, video, &probe.container)
        {
            out.push(Warning::IptPictureLosesDolbyVision { track, picture });
        }
    }

    out
}

/// The profile of `video` when its picture is IPT and the spec writes its
/// stream without its Dolby Vision. Such a picture shows in wrong colours.
/// `set` holds the track's intents. `container` is the file the track is
/// in. A removal leaves the RPUs out. So does an encode that does not carry
/// them. Validation refuses a copy with them into WebM. RPUs from a file
/// replace the track's own, so the stream keeps RPUs. Validation refuses
/// an encode of a file whose video takes none (neither Matroska nor MP4),
/// which loses nothing
fn ipt_picture_losing_dolby_vision(
    spec: &RemuxSpec,
    track: TrackRef,
    set: Option<&VideoIntents>,
    video: &VideoTrack,
    container: &ContainerInfo,
) -> Option<DvProfile> {
    let picture = ipt_picture(video)?;
    if container_refuses_encode(set, container) {
        return None;
    }

    let into_webm = spec.keeps_in_webm(track);
    // an HDR10+ intent alone leaves the track's RPUs as they are
    let changes_rpus = set.is_some_and(|set| set.encode.is_some() || set.dolby_vision.is_some());
    let carried = carries_rpu(video, set, container, into_webm);
    let lost = changes_rpus && !carried;

    (lost && spec.writes_stream(track)).then_some(picture)
}

/// The tracks the spec keeps or transforms, each once
fn kept_or_transformed(spec: &RemuxSpec) -> impl Iterator<Item = TrackRef> + '_ {
    let untransformed = (spec.tracks.iter().map(TrackSelection::track_ref))
        .filter(|&track| spec.transform(track).is_none());

    spec.transforms.iter().map(|t| t.track).chain(untransformed)
}

/// Kept image attachments players will not find
fn cover_naming(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let Some(input) = probes.first() else {
        return Vec::new();
    };

    input
        .attachments
        .iter()
        .filter(|a| spec.kept_attachments().any(|id| id == a.id))
        .filter(|a| a.is_image())
        .filter_map(|a| {
            let filename = a.filename.clone()?;
            (!is_cover_name(&filename)).then_some(Warning::CoverNaming { id: a.id, filename })
        })
        .collect()
}

/// Kept attachments an attached file will be stored beside under the
/// same name
fn name_clashes(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let Some(input) = probes.first() else {
        return Vec::new();
    };
    let attached: Vec<String> = spec
        .attached_files()
        .map(|(path, name)| attachment_name(path, name))
        .collect();

    input
        .attachments
        .iter()
        .filter(|a| spec.kept_attachments().any(|id| id == a.id))
        .filter_map(|a| {
            let filename = a.filename.clone()?;
            attached
                .contains(&filename)
                .then_some(Warning::NameClash { id: a.id, filename })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{Attachment, Track};
    use crate::spec::{AttachmentSelection, Downmix};
    use crate::testing::{attachment, audio, info, plan_context, subtitle, video};

    #[test]
    fn leaving_out_the_default_audio_track_is_warned_of() {
        let mut main = audio(1);
        main.common_mut().unwrap().default = true;
        let probe = info(vec![video(0), main, audio(2)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let warned = |spec: &RemuxSpec| {
            warnings(spec, &plan_context(&probe)).contains(&Warning::NoDefaultAudio)
        };

        assert!(!warned(&spec));
        spec.tracks.retain(|t| t.id != 1);
        assert!(warned(&spec));
        spec.tracks[1].default = Some(true);
        assert!(!warned(&spec), "another track is made the default");
    }

    /// The muxer writes every track plain but one whose encoding its
    /// reader does not undo. The warning is of the muxer's files, and a
    /// file mkvmerge writes has none. It writes each one whose input is no
    /// Matroska file
    #[test]
    fn a_track_the_muxer_keeps_as_it_is_stored_is_warned_of() {
        use crate::probe::TrackEncoding;
        let compressed = |algorithm| TrackEncoding { kind: 0, algorithm };
        let mut zlib = subtitle(1);
        zlib.common_mut().unwrap().content_encodings = vec![compressed(0)];
        let mut bzlib = subtitle(2);
        bzlib.common_mut().unwrap().content_encodings = vec![compressed(1)];
        let probe = crate::testing::matroska_info(vec![video(0), zlib, bzlib]);
        let warned = |probe: &MediaInfo| {
            let spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
            let all = warnings(&spec, &plan_context(probe));
            let lines = all.iter().map(ToString::to_string);
            lines.collect::<Vec<String>>()
        };

        assert_eq!(
            warned(&probe),
            [
                "subtitle #2 is compressed with bzlib, which remuxkit does not undo: the output \
                 holds it as it is stored"
            ]
        );
        let mut of_another_format = probe.clone();
        of_another_format.container.format = Some("mpegts".to_owned());
        assert_eq!(warned(&of_another_format), Vec::<String>::new());
    }

    fn lasting(track: Track, secs: f64) -> Track {
        match track {
            Track::Audio(mut a) => {
                a.common.duration_secs = Some(secs);
                Track::Audio(a)
            }
            Track::Subtitle(mut s) => {
                s.common.duration_secs = Some(secs);
                Track::Subtitle(s)
            }
            other => other,
        }
    }

    #[test]
    fn a_borrowed_track_far_from_the_input_is_flagged() {
        let mut input = info(vec![video(0), audio(1)]);
        input.container.duration_secs = Some(7200.0);
        let extra = info(vec![
            lasting(audio(0), 6900.0),
            lasting(audio(1), 7203.0),
            lasting(subtitle(2), 100.0),
        ]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("other.mkv".into(), &extra), Some(1));

        let found = warnings(
            &spec,
            &PlanContext {
                sources: vec![input.clone(), extra.clone()],
                ..PlanContext::default()
            },
        );
        assert_eq!(
            found,
            [Warning::DurationGap {
                track: TrackRef::new(1, 0),
                kind: TrackKind::Audio,
                secs: 6900.0,
                input_secs: 7200.0,
            }],
            "within the tolerance passes; subtitles are not checked"
        );
        assert_eq!(
            found[0].to_string(),
            "audio #A0 runs 1:55:00, the input 2:00:00"
        );
        assert_eq!(found[0].attachment(), None);

        let mut unknown = input.clone();
        unknown.container.duration_secs = None;
        assert!(
            warnings(
                &spec,
                &PlanContext {
                    sources: vec![unknown, extra],
                    ..PlanContext::default()
                }
            )
            .is_empty(),
            "nothing to compare against"
        );

        // a bare stream's length comes from its file
        let mut bare = info(vec![audio(0)]);
        bare.container.duration_secs = Some(3600.0);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("x.ac3".into(), &bare), Some(1));
        assert_eq!(
            warnings(
                &spec,
                &PlanContext {
                    sources: vec![input, bare],
                    ..PlanContext::default()
                }
            )
            .len(),
            1
        );
    }

    #[test]
    fn an_encode_is_warned_of_what_it_loses() {
        use crate::spec::{AudioEncode, TrackTransform};
        // TrueHD Atmos 7.1 #1, then AC-3 5.1 #2 and stereo #3, as recorded
        let probe = crate::testing::fixture("green-mile");
        let encode = |id, codec, bitrate_kbps| TrackTransform {
            track: TrackRef::input(id),
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec,
                    bitrate_kbps,
                    downmix: None,
                }),
                ..AudioIntents::default()
            }),
        };
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms = vec![
            encode(1, AudioCodec::Eac3, Some(1024)),
            encode(2, AudioCodec::Aac, Some(192)),
            encode(3, AudioCodec::Flac, None),
        ];

        let found = |spec: &RemuxSpec| -> Vec<Warning> {
            warnings(spec, &plan_context(&probe))
                .into_iter()
                .filter(|w| w.track().is_some_and(|t| t.source == 0))
                .collect()
        };
        let lines: Vec<String> = found(&spec).iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "audio #1 carries Dolby Atmos: encoding it to eac3 drops the objects",
                "audio #1 has 8 channels: encoding it to eac3 downmixes it to 6",
                "audio #2 is already lossy ac3: encoding it to aac lowers its quality further",
            ],
            "TrueHD is lossless, and FLAC loses nothing more"
        );
        assert_eq!(
            found(&spec)[0].track(),
            Some(TrackRef::input(1)),
            "its row shows it"
        );

        // Opus writes all eight channels
        spec.transforms = vec![encode(1, AudioCodec::Opus, Some(512))];
        let downmixed = |spec: &RemuxSpec| {
            let found = found(spec);
            found.iter().any(|w| matches!(w, Warning::Downmixed { .. }))
        };
        assert!(!downmixed(&spec));

        // a downmix that was asked for is no surprise
        let mut asked = encode(1, AudioCodec::Eac3, Some(1024));
        if let Intents::Audio(audio) = &mut asked.intents {
            audio.encode.as_mut().unwrap().downmix = Some(Downmix::Surround51);
        }
        spec.transforms = vec![asked];
        assert!(!downmixed(&spec));
    }

    #[test]
    fn a_video_encode_is_warned_of_the_dynamic_metadata_it_leaves_behind() {
        use crate::mp4::CarryEditRefusal;
        use crate::probe::{BitstreamInfo, Mp4Answer, Mp4Facts};
        use crate::spec::{
            DolbyVision, Extraction, Hdr10Plus, Preset, TrackTransform, VideoEncode, VideoEncoder,
            VideoIntents, X265Preset,
        };
        use crate::testing::{
            as_av1_track, brighter_fel, dolby_vision_7, hdr10, matroska_info, mp4_carry_facts,
        };
        let encoded_to = |codec| {
            let preset = match codec {
                VideoCodec::Hevc => Preset::X265(X265Preset::Slow),
                VideoCodec::Av1 => Preset::SvtAv1(4),
            };
            let encode = VideoEncode {
                codec,
                encoder: VideoEncoder::Cpu,
                quality: 20,
                preset: Some(preset),
                crop: None,
                scale: None,
                fel: None,
                parallelism: None,
            };
            TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(VideoIntents {
                    encode: Some(encode),
                    ..VideoIntents::default()
                }),
            }
        };
        // the loss warnings of `spec` on `probe`
        let losses = |spec: &RemuxSpec, probe: &MediaInfo| -> Vec<Warning> {
            let found = warnings(spec, &plan_context(probe));
            let lost = |warning: &Warning| matches!(warning, Warning::DynamicMetadataLost { .. });
            found.into_iter().filter(lost).collect()
        };
        // the warning that track 0 loses each kind passed as true, for
        // `cause`
        let loss = |dolby_vision, enhancement_layer, hdr10plus, cause| {
            let lost = DynamicMetadata {
                dolby_vision,
                enhancement_layer,
                hdr10plus,
            };
            [Warning::DynamicMetadataLost {
                track: TrackRef::input(0),
                lost,
                cause,
            }]
        };
        // `output` keeps the track, its encode given `set`
        let losses_of = |probe: &MediaInfo, set: VideoIntents, output: &str| {
            let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", output);
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(set),
            }];
            losses(&spec, probe)
        };
        let encoded = |codec| encoded_to(codec).intents.video().unwrap().clone();
        let losses_of_encode =
            |probe: &MediaInfo, codec| losses_of(probe, encoded(codec), "out.mkv");
        // a kept encode that is also extracted
        let losses_kept_and_extracted = |probe: &MediaInfo, codec| {
            let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
            spec.transforms = vec![encoded_to(codec)];
            spec.extracts = vec![Extraction::track(TrackRef::input(0), "in.ivf")];
            losses(&spec, probe)
        };
        let with_hdr10plus_at = |version, mut track: Track| {
            if let Track::Video(video) = &mut track {
                video.bitstream = Some(BitstreamInfo {
                    hdr10plus: true,
                    hdr10plus_version: Some(version),
                    ..BitstreamInfo::default()
                });
            }
            track
        };

        // the pass carries both into either codec, extracted or not. It
        // carries HDR10+ out of an AV1 track too
        let all = matroska_info(vec![with_hdr10plus_at(1, dolby_vision_7(0))]);
        let mut av1 = matroska_info(vec![with_hdr10plus_at(1, hdr10(0))]);
        if let Track::Video(video) = &mut av1.tracks[0] {
            as_av1_track(video);
        }
        for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
            for source in [&all, &av1] {
                assert_eq!(losses_of_encode(source, codec), [], "{codec}");
                assert_eq!(losses_kept_and_extracted(source, codec), [], "{codec}");
            }
        }

        // a WebM file takes the HDR10+ and not the track's own RPUs. A
        // removal asks for that loss
        assert_eq!(
            losses_of(&all, encoded(VideoCodec::Av1), "out.webm"),
            loss(true, true, false, MetadataLossCause::Webm)
        );
        let removed = VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            ..encoded(VideoCodec::Av1)
        };
        assert!(losses_of(&all, removed, "out.webm").is_empty());
        // a bake keeps the picture the enhancement layer composes
        let fel = matroska_info(vec![brighter_fel(0)]);
        assert_eq!(
            losses_of(&fel, encoded(VideoCodec::Av1), "out.webm"),
            loss(true, false, false, MetadataLossCause::Webm)
        );

        // the pass finds HDR10+ at version 1 alone. A drop asks for the loss
        let version_0 = matroska_info(vec![with_hdr10plus_at(0, hdr10(0))]);
        assert_eq!(
            losses_of_encode(&version_0, VideoCodec::Hevc),
            loss(false, false, true, MetadataLossCause::Hdr10PlusVersion(0))
        );
        let dropped = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            ..encoded(VideoCodec::Av1)
        };
        assert!(losses_of(&version_0, dropped, "out.mkv").is_empty());
        let plus = matroska_info(vec![with_hdr10plus_at(1, hdr10(0))]);

        // the pass reads them out of an MP4 track that remuxkit's MP4 reader
        // serves for the carry. The warning names the reader's refusal, in a
        // job mkvmerge writes: here the track has no track_ID, and the muxer
        // does not take it. The mux feeds the reader's frames to the encode,
        // and the refusal does not stand in its job
        let mut mp4 = plus;
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let with_carry = |carry| {
            let mut mp4 = mp4.clone();
            mp4.tracks[0].common_mut().unwrap().mp4 = Some(Mp4Facts {
                carry,
                ..mp4_carry_facts()
            });
            mp4
        };
        let served = with_carry(Mp4Answer::Served);
        assert_eq!(losses_of_encode(&served, VideoCodec::Hevc), []);
        let refusal = Mp4Refusal::CarryEdit(CarryEditRefusal::EmptyEdit);
        let fed = with_carry(Mp4Answer::Refused(refusal));
        assert_eq!(losses_of_encode(&fed, VideoCodec::Hevc), []);
        let mut refused = fed;
        refused.tracks[0].common_mut().unwrap().number = None;
        let refused_loss = loss(
            false,
            false,
            true,
            MetadataLossCause::Mp4CarryRefused(refusal),
        );
        assert_eq!(losses_of_encode(&refused, VideoCodec::Hevc), refused_loss);
        // a track the reader has no facts of is not served
        let unread = loss(
            false,
            false,
            true,
            MetadataLossCause::Mp4CarryRefused(Mp4Refusal::NoTrack),
        );
        assert_eq!(losses_of_encode(&mp4, VideoCodec::Hevc), unread);

        let mut spec = RemuxSpec::keeping_all(&refused, "in.mp4", "out.mkv");
        spec.transforms = vec![encoded_to(VideoCodec::Hevc)];
        let found = warnings(&spec, &plan_context(&refused));
        assert_eq!(
            found[0].track(),
            Some(TrackRef::input(0)),
            "its row shows it"
        );

        // nor out of a track of another codec
        let mut h264 = matroska_info(vec![with_hdr10plus_at(1, hdr10(0))]);
        let common = h264.tracks[0].common_mut().unwrap();
        (common.codec, common.codec_id) = ("h264".to_owned(), Some("V_MPEG4/ISO/AVC".to_owned()));
        assert_eq!(
            losses_of_encode(&h264, VideoCodec::Hevc),
            loss(false, false, true, MetadataLossCause::UnreadSource)
        );
    }

    #[test]
    fn an_encode_into_webm_extracted_beside_it_is_warned_of_both_losses() {
        use crate::spec::{Extraction, TrackTransform, VideoIntents};
        use crate::testing::{matroska_info, svt_av1_encode, wide_pq_dolby_vision};

        let p81 = DvProfile::P8 { compat_id: 1 };
        let probe = matroska_info(vec![wide_pq_dolby_vision(0, p81, 8, None)]);
        let causes = |extracted: bool| {
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.webm");
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(VideoIntents {
                    encode: Some(svt_av1_encode()),
                    ..VideoIntents::default()
                }),
            }];
            if extracted {
                spec.extracts = vec![Extraction::track(TrackRef::input(0), "in.ivf")];
            }

            let found = warnings(&spec, &plan_context(&probe)).into_iter();
            let causes = found.filter_map(|warning| match warning {
                Warning::DynamicMetadataLost { cause, .. } => Some(cause),
                _ => None,
            });
            causes.collect::<Vec<_>>()
        };

        // the encode is carried once, for the WebM and its extraction
        assert_eq!(causes(false), [MetadataLossCause::Webm]);
        assert_eq!(causes(true), [MetadataLossCause::WebmAndItsExtraction]);
    }

    #[test]
    fn hdr10plus_into_av1_without_a_mastering_display_is_warned_of() {
        use std::slice::from_ref;

        use crate::probe::{BitstreamInfo, DvProfile, Hdr10Info};
        use crate::spec::{
            Destination, DolbyVision, Extraction, Hdr10Plus, TrackTransform, VideoIntents,
        };
        use crate::static_hdr10::tests::{LEVEL6_1000, P3_1000_PROBED, P3_D65};
        use crate::testing::{
            as_av1_track, brighter_fel, hdr10, matroska_info, qsv_av1_encode, svt_av1_encode,
            wide_pq_dolby_vision, x265_encode,
        };

        let hdr10plus = |mastered: bool| {
            let mut track = hdr10(0);
            if let Track::Video(video) = &mut track {
                video.bitstream = Some(BitstreamInfo {
                    hdr10plus: true,
                    hdr10plus_version: Some(1),
                    ..BitstreamInfo::default()
                });
                video.hdr10 = mastered.then_some(P3_1000_PROBED);
            }
            matroska_info(vec![track])
        };
        let svt_av1 = svt_av1_encode();
        let without_display = |warning: &Warning| {
            matches!(warning, Warning::Av1Hdr10PlusWithoutMasteringDisplay { .. })
        };
        let found = |probe: &MediaInfo, set: VideoIntents| {
            let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(set),
            }];
            let found = warnings(&spec, &plan_context(probe));
            found
                .into_iter()
                .filter(without_display)
                .collect::<Vec<_>>()
        };
        let encoded = |encode| VideoIntents {
            encode: Some(encode),
            ..VideoIntents::default()
        };

        let warned = Warning::Av1Hdr10PlusWithoutMasteringDisplay {
            track: TrackRef::input(0),
        };
        assert_eq!(
            found(&hdr10plus(false), encoded(svt_av1)),
            from_ref(&warned)
        );
        assert_eq!(found(&hdr10plus(true), encoded(svt_av1)), []);
        assert_eq!(found(&hdr10plus(false), encoded(x265_encode())), []);
        let dropped = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            ..encoded(svt_av1)
        };
        assert_eq!(found(&hdr10plus(false), dropped), []);

        // a JSON written into an AV1 track without an encode. The track's
        // own HDR10+ stays as it was
        let in_av1 = |mastered| {
            let mut probe = hdr10plus(mastered);
            if let Track::Video(video) = &mut probe.tracks[0] {
                as_av1_track(video);
            }
            probe
        };
        let json = VideoIntents {
            hdr10plus: Some(Hdr10Plus::File("in.json".into())),
            ..VideoIntents::default()
        };
        assert_eq!(found(&in_av1(false), json.clone()), from_ref(&warned));
        assert_eq!(found(&in_av1(true), json.clone()), []);
        assert_eq!(found(&hdr10plus(false), json.clone()), []);
        // and a measurement, as a JSON
        let measured = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Measured),
            ..VideoIntents::default()
        };
        assert_eq!(found(&in_av1(false), measured.clone()), from_ref(&warned));
        assert_eq!(found(&in_av1(true), measured.clone()), []);
        assert_eq!(found(&hdr10plus(false), measured.clone()), []);
        // an extraction of the metadata alone writes no AV1
        for set in [json, measured] {
            let probe = in_av1(false);
            let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
            spec.extracts = vec![Extraction::hdr10plus(TrackRef::input(0), "out.json")];
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(set),
            }];
            let listed = warnings(&spec, &plan_context(&probe));
            assert!(!listed.iter().any(without_display), "{listed:?}");
        }

        let own_rpus_removed = VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        };
        assert_eq!(found(&in_av1(false), own_rpus_removed), []);

        // a bake writes the static values of the composed picture: L6's
        // peak with the track's primaries. This track has no mastering
        // peak, and its FEL's L6 gives the bake one of 4000 nits
        let fel = |primaries| {
            let mut track = brighter_fel(0);
            if let Track::Video(video) = &mut track {
                let hdr10 = video.hdr10.as_mut().unwrap();
                (hdr10.max_luminance, hdr10.mastering_primaries) = (None, primaries);
            }
            matroska_info(vec![track])
        };
        let baked_to_81 = VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: Some(Hdr10Plus::Measured),
            ..encoded(svt_av1)
        };
        assert_eq!(found(&fel(Some(P3_D65)), baked_to_81.clone()), []);
        // an L6 floor of 0 is a floor of 0 nits, where the track gives none
        let mut black_floor = fel(Some(P3_D65));
        if let Track::Video(video) = &mut black_floor.tracks[0] {
            video.hdr10.as_mut().unwrap().min_luminance = None;
            let level6 = video.rpu.as_mut().unwrap().level6.as_mut().unwrap();
            level6.min_display_mastering_luminance = 0;
        }
        assert_eq!(found(&black_floor, baked_to_81.clone()), []);
        // a bake into a GPU's AV1 gets no warning. A pass writes its values
        let baked_on_qsv = VideoIntents {
            encode: Some(qsv_av1_encode()),
            ..baked_to_81.clone()
        };
        assert_eq!(found(&fel(Some(P3_D65)), baked_on_qsv), []);
        // L6 has no primaries, so the bake writes no mastering display
        // without the track's
        assert_eq!(found(&fel(None), baked_to_81), from_ref(&warned));

        // a P8.1 track whose display has no valid luminance, as a swapped
        // floor and peak leave it. An encode that carries its RPUs takes
        // the luminance from their L6
        let p81 = |primaries| {
            let mut track = wide_pq_dolby_vision(0, DvProfile::P8 { compat_id: 1 }, 8, None);
            if let Track::Video(video) = &mut track {
                video.bitstream = Some(BitstreamInfo {
                    hdr10plus: true,
                    hdr10plus_version: Some(1),
                    ..BitstreamInfo::default()
                });
                video.hdr10 = Some(Hdr10Info {
                    max_luminance: None,
                    min_luminance: None,
                    mastering_primaries: primaries,
                    ..P3_1000_PROBED
                });
                video.rpu.as_mut().unwrap().level6 = Some(LEVEL6_1000);
            }
            matroska_info(vec![track])
        };
        assert_eq!(found(&p81(Some(P3_D65)), encoded(svt_av1)), []);
        assert_eq!(found(&p81(None), encoded(svt_av1)), from_ref(&warned));
        // an L6 floor of 0 is a floor of 0 nits
        let mut black_floor = p81(Some(P3_D65));
        if let Track::Video(video) = &mut black_floor.tracks[0] {
            let level6 = video.rpu.as_mut().unwrap().level6.as_mut().unwrap();
            level6.min_display_mastering_luminance = 0;
        }
        assert_eq!(found(&black_floor, encoded(svt_av1)), []);
        // a pass writes L6's display into a GPU's AV1. Neither the track nor
        // L6 gives one without the track's primaries
        let qsv_av1 = encoded(qsv_av1_encode());
        assert_eq!(found(&p81(Some(P3_D65)), qsv_av1.clone()), []);
        assert_eq!(found(&p81(None), qsv_av1), from_ref(&warned));
        let removed = VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            ..encoded(svt_av1)
        };
        assert_eq!(found(&p81(Some(P3_D65)), removed), from_ref(&warned));
    }

    #[test]
    fn a_brighter_fel_left_out_without_a_bake_is_warned_of() {
        use crate::spec::{
            DolbyVision, FelUse, PeakSource, TrackTransform, VideoEncode, VideoIntents,
        };
        use crate::testing::{brighter_fel, matroska_info, qsv_av1_encode, x265_encode};

        let lines = |probe: &MediaInfo, set: VideoIntents| -> Vec<String> {
            let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(set),
            }];
            let found = warnings(&spec, &plan_context(probe));
            found.iter().map(ToString::to_string).collect()
        };
        let dv_pass = |target, source| VideoIntents {
            dolby_vision: Some(DolbyVision {
                target,
                source,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        };
        let to = |target| dv_pass(target, RpuSource::Track);
        let fel = matroska_info(vec![brighter_fel(0)]);

        let dropped = ["video #0 loses its FEL, which carries extra brightness information"];
        assert_eq!(lines(&fel, to(DvTarget::Profile81)), dropped);
        assert_eq!(lines(&fel, to(DvTarget::Profile81Mapped)), dropped);
        assert_eq!(lines(&fel, to(DvTarget::Mel)), dropped);
        let file = RpuSource::File("scenes.bin".into());
        assert_eq!(lines(&fel, dv_pass(DvTarget::Profile81, file)), dropped);

        // RPUs that are not the track's own leave its FEL out too
        let from_file = dv_pass(DvTarget::Keep, RpuSource::File("scenes.bin".into()));
        assert_eq!(lines(&fel, from_file), dropped);
        let generated = RpuSource::Hdr10Plus {
            peak: PeakSource::default(),
            file: None,
        };
        assert_eq!(lines(&fel, dv_pass(DvTarget::Keep, generated)), dropped);

        // the FEL stays, or the user dropped Dolby Vision
        assert!(lines(&fel, to(DvTarget::Keep)).is_empty());
        assert!(lines(&fel, to(DvTarget::Removed)).is_empty());

        // an encode bakes the FEL, or leaves it out with the base layer
        let encoded = |fel_use| VideoIntents {
            encode: Some(VideoEncode {
                fel: fel_use,
                ..x265_encode()
            }),
            ..to(DvTarget::Profile81)
        };
        assert!(lines(&fel, encoded(None)).is_empty());
        assert_eq!(lines(&fel, encoded(Some(FelUse::BaseLayer))), dropped);
        // a GPU's AV1 bakes it as the CPU does
        let on_qsv_av1 = VideoIntents {
            encode: Some(qsv_av1_encode()),
            ..to(DvTarget::Profile81)
        };
        assert!(lines(&fel, on_qsv_av1).is_empty());

        // a FEL that only adds precision. The HDR10 metadata gives its L6
        // values
        let mut precise = fel.clone();
        if let Track::Video(video) = &mut precise.tracks[0] {
            let hdr10 = video.hdr10.as_mut().unwrap();
            (hdr10.max_cll, hdr10.max_fall) = (Some(5183), Some(1180));
            hdr10.max_luminance = Some(4000.0);
        }
        assert!(lines(&precise, to(DvTarget::Profile81)).is_empty());
        // a profile 8 track has no FEL
        let mut profile_8 = fel;
        if let Track::Video(video) = &mut profile_8.tracks[0] {
            let rpu = video.rpu.as_mut().unwrap();
            (rpu.profile, rpu.enhancement) = (8, None);
        }
        assert!(lines(&profile_8, to(DvTarget::Profile81)).is_empty());
    }

    #[test]
    fn an_encode_that_drops_a_dialnorm_is_warned_of() {
        use crate::spec::{AudioEncode, TrackTransform};
        let lines = |dialnorm: Option<i8>, codec: AudioCodec| -> Vec<String> {
            let mut eac3 = audio(1);
            if let Track::Audio(a) = &mut eac3 {
                a.common.codec = "eac3".to_owned();
                a.dialnorm = dialnorm;
            }
            let probe = info(vec![video(0), eac3]);
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(1),
                intents: Intents::Audio(AudioIntents {
                    encode: Some(AudioEncode {
                        codec,
                        bitrate_kbps: None,
                        downmix: None,
                    }),
                    ..AudioIntents::default()
                }),
            }];
            let found = warnings(&spec, &plan_context(&probe));
            let lost = |w: &&Warning| matches!(w, Warning::DialnormLost { .. });
            found.iter().filter(lost).map(ToString::to_string).collect()
        };

        assert_eq!(
            lines(Some(-22), AudioCodec::Flac),
            [
                "audio #1 has a dialnorm of -22 dB: encoding it to flac plays it 9 dB louder on a receiver that applies dialnorm"
            ]
        );
        // AC-3 and E-AC-3 are written with it, and -31 changes nothing
        assert!(lines(Some(-22), AudioCodec::Ac3).is_empty());
        assert!(lines(Some(-22), AudioCodec::Eac3).is_empty());
        assert!(lines(Some(-31), AudioCodec::Flac).is_empty());
        assert!(lines(None, AudioCodec::Flac).is_empty());
    }

    fn named(id: u64, filename: &str, mimetype: &str) -> Attachment {
        let mut a = attachment(id);
        a.filename = Some(filename.to_owned());
        a.mimetype = Some(mimetype.to_owned());
        a
    }

    #[test]
    fn a_kept_image_off_the_cover_names_is_flagged() {
        let mut input = info(vec![video(0)]);
        input.attachments = vec![
            named(1, "poster.jpg", "image/jpeg"),
            named(2, "cover.png", "image/png"),
            named(3, "a.ttf", "font/ttf"),
        ];
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");

        let found = warnings(&spec, &plan_context(&input));
        assert_eq!(
            found,
            [Warning::CoverNaming {
                id: 1,
                filename: "poster.jpg".to_owned()
            }],
            "reserved names and non-images pass; no duration needed"
        );
        assert_eq!(found[0].track(), None);
        assert_eq!(found[0].attachment(), Some(1));
        assert_eq!(
            found[0].to_string(),
            "attachment #1 · poster.jpg not named cover.* or cover_land.*: players will not show it as cover art"
        );

        // a job that leaves the container alone carries no cover art
        let mut alone = spec.clone();
        alone.destination = crate::spec::Destination::Untouched;
        assert!(warnings(&alone, &plan_context(&input)).is_empty());

        // dropping it settles the matter
        spec.attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(1)));
        assert!(warnings(&spec, &plan_context(&input)).is_empty());
    }

    #[test]
    fn an_attached_name_a_kept_attachment_carries_is_flagged() {
        let mut input = info(vec![video(0)]);
        input.attachments = vec![
            named(1, "cover.png", "image/png"),
            named(2, "a.ttf", "font/ttf"),
        ];
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        spec.attachments.extend([
            AttachmentSelection::Attach {
                path: "art.png".into(),
                name: Some("cover.png".to_owned()),
            },
            AttachmentSelection::Attach {
                path: "fonts/a.ttf".into(),
                name: None,
            },
        ]);

        let found = warnings(&spec, &plan_context(&input));
        assert_eq!(
            found,
            [
                Warning::NameClash {
                    id: 1,
                    filename: "cover.png".to_owned()
                },
                Warning::NameClash {
                    id: 2,
                    filename: "a.ttf".to_owned()
                },
            ],
            "the stored name counts, whether given or the file's own"
        );
        assert_eq!(found[0].attachment(), Some(1));
        assert_eq!(
            found[0].to_string(),
            "attachment #1 · cover.png attached again under this name: the output carries both, or one when the files are the same"
        );

        // excluding the input's copy settles it
        spec.attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(_)));
        assert!(warnings(&spec, &plan_context(&input)).is_empty());
    }
}
