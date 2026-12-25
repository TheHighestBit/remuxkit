use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use iced::widget::text::Wrapping;
use iced::widget::{
    Id, TextInput, button, column, container, responsive, row, space, text, text_input, toggler,
};
use iced::{Center, Fill, Right, Shrink};
use remuxkit_core::changes::dolby_vision_change;
use remuxkit_core::encoder_parameters::SavedSets;
use remuxkit_core::ops::probe_as_the_job_reads;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{ContainerInfo, Level6, MediaInfo, TrackKind, VideoTrack};
use remuxkit_core::spec::{
    ActiveArea, CmVersion, DolbyVision, DvTarget, EncoderSettings, ExtractRef, FelUse, Hdr10Plus,
    HdrMetadataFiles, Intents, Offer, PeakSource, PictureCrop, Preset, RemuxSpec, RpuSource,
    ScaleToFit, TrackRef, TrackSelection, VideoCodec, VideoEncode, VideoIntents, WrittenInto,
    bake_measures_hdr10plus, carries_hdr10plus, carries_rpu, class_offers,
    encode_allows_metadata_changes, encode_rules_out, ipt_picture, kept_rpus, offers, output_codec,
    starting_rpu, webm_rules_out, written_stream_targets,
};

use super::Message;
use super::rows::extract_pill;
use crate::files::{CropDetection, Edits, LineTrial, short_name};
use crate::focus::{Area as FocusArea, Focus};
use crate::theme::{self, Element, Section, Theme};
use crate::widgets::{self, Picker, Tone, hairline, mono};

mod decode_on;
mod dolby_vision;
mod encode;
mod encode_on;
mod goal;
mod hdr10plus;
mod many;
mod sync;
mod video_encode;

pub use decode_on::{DecodeOnFacts, decode_on_picker};
pub use dolby_vision::{Area, RpuSourceChoice, peak_hint, target_hint};
pub use encode::AudioEdit;
pub(super) use encode::{audio_edited, starting_derived_encode};
pub(crate) use encode_on::encode_on_label;
pub use encode_on::{EncodeOnFacts, EncodeOnPick};
use encode_on::{encode_on_picker, picked_device};
pub use goal::first_goal;
pub(crate) use many::standing_of_all;
pub use many::{
    ManyTrack, Subject, Typed, extracts_metadata, first_hdr10plus, processing_of_many,
    takes_dolby_vision_edit, takes_encode,
};
pub use sync::Drafts as SyncDrafts;
#[cfg(test)]
pub(super) use sync::Shared;
pub use sync::SyncField;
pub(crate) use video_encode::{
    LineField, ShownLine, line_field, line_field_of_many, line_view, saved_picker,
};

/// The stop of `‹ back`
pub const BACK: Id = Id::new("processing.back");

/// One control of a video section
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEdit {
    /// The encode switch
    Encode(bool),
    /// An `Encode on` pick, with the quality start of the encode's codec on
    /// the entry the picker showed before the pick
    EncodeOn(EncodeOnPick, Option<u8>),
    /// The codec picker, with the codec's quality start on the GPU the
    /// encode runs on. `None` for the encoder's own start
    Codec(VideoCodec, Option<u8>),
    /// The quality field
    Quality(u8),
    /// The encode's preset picker
    Preset(Preset),
    /// The encode's parallelism picker. `None` is SVT-AV1's own pick
    Parallelism(Option<u8>),
    /// A press in the bar of the encode's two modes: `true` for Expert,
    /// `false` for Simple. Simple starts the quality, the preset and the
    /// parallelism again. The number is the quality start of the encode's
    /// codec on the GPU the encode runs on, and `None` for the encoder's
    /// own start. A press of the mode in use changes nothing
    Expert(bool, Option<u8>),
    /// One field of the encode's crop
    CropSide(Side, u16),
    /// The same, of a picture of this width and height. Any other keeps its
    /// crop
    CropSideOf((u32, u32), Side, u16),
    /// What a crop detection found. `None` is a picture without bars
    Crop(Option<PictureCrop>),
    /// The size picker. `None` is the cropped picture's own size
    Scale(Option<ScaleToFit>),
    /// The width field of the size. The picture is scaled down until it is
    /// no wider
    ScaleWidth(u16),
    /// The height field of the size. The picture is scaled down until it
    /// is no taller
    ScaleHeight(u16),
    /// The Bake FEL switch. `true` is `FelUse::Composed`
    BakeFel(bool),
    /// The Dolby Vision switch
    DolbyVision(bool),
    /// The RPU source picker. A choice that needs a file comes as
    /// `FilePicked` once the file is picked
    RpuSource(RpuSourceChoice),
    /// The peak picker of generated RPUs
    Peak(PeakSource),
    Target(DvTarget),
    /// The active area picker
    Area(Area),
    /// One field of the active area
    Offset(Side, u16),
    /// The L6 picker. `true` is `edit`
    Level6(bool),
    /// One field of L6
    Luminance(Luminance, u16),
    /// The CM version picker. `true` is v2.9
    CmVersion(bool),
    /// The HDR10+ switch, and its picker's `drop`
    Hdr10Plus(bool),
    /// The HDR10+ picker's `measure`. A track whose picture cannot be
    /// measured is passed by
    MeasureHdr10Plus,
    /// Drops the HDR10+ of a track that has it. `false` keeps it again. The
    /// tracks without HDR10+ are passed by
    DropAllHdr10Plus(bool),
    /// Measures HDR10+ from the picture of a track that has none. The
    /// tracks that have it keep theirs
    MeasureMissingHdr10Plus(bool),
    /// A file picked for a section, before it is read
    FilePicked(HdrFilePurpose, PathBuf),
    /// A picked file was read. A set whose source is that file moves to
    /// the file's targets
    FileRead(PathBuf),
}

impl VideoEdit {
    /// Whether the edit picks where the RPUs come from, or what they become.
    /// A bulk edit's goal picks both
    pub(crate) fn picks_rpus_or_target(&self) -> bool {
        matches!(
            self,
            VideoEdit::DolbyVision(_)
                | VideoEdit::RpuSource(_)
                | VideoEdit::Peak(_)
                | VideoEdit::Target(_)
                | VideoEdit::FilePicked(HdrFilePurpose::Rpu | HdrFilePurpose::Generate, _)
        )
    }

    /// Whether the edit changes the RPUs and keeps their profile
    pub(crate) fn edits_rpus(&self) -> bool {
        self.edits_dolby_vision() && !self.picks_rpus_or_target()
    }

    /// Whether the edit is one of the HDR10+ section's
    pub(crate) fn edits_hdr10plus(&self) -> bool {
        matches!(
            self,
            VideoEdit::Hdr10Plus(_)
                | VideoEdit::MeasureHdr10Plus
                | VideoEdit::DropAllHdr10Plus(_)
                | VideoEdit::MeasureMissingHdr10Plus(_)
                | VideoEdit::FilePicked(HdrFilePurpose::Hdr10Plus, _)
        )
    }

    /// Whether the edit is one of the Dolby Vision section's
    pub(crate) fn edits_dolby_vision(&self) -> bool {
        matches!(
            self,
            VideoEdit::DolbyVision(_)
                | VideoEdit::RpuSource(_)
                | VideoEdit::Peak(_)
                | VideoEdit::Target(_)
                | VideoEdit::Area(_)
                | VideoEdit::Offset(..)
                | VideoEdit::Level6(_)
                | VideoEdit::Luminance(..)
                | VideoEdit::CmVersion(_)
                | VideoEdit::FilePicked(HdrFilePurpose::Rpu | HdrFilePurpose::Generate, _)
        )
    }
}

/// What a video section picks a file for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrFilePurpose {
    /// The RPUs written in place of the track's
    Rpu,
    /// The HDR10+ JSON the RPUs are generated from
    Generate,
    /// The HDR10+ JSON written in place of the track's metadata
    Hdr10Plus,
}

/// A side of the picture, for an active area offset or a crop
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// One of L6's four values
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Luminance {
    /// The mastering display's peak
    Max,
    /// Its floor
    Min,
    /// MaxCLL
    Cll,
    /// MaxFALL
    Fall,
}

/// The track's intents with `edit` applied to `current`. `reads` gives
/// the probe of the track's file as the job reads it once the track takes
/// the video intents it is given (`probe_as_the_job_reads`). `files` holds
/// what each picked file was read to hold. An encode switched on starts on
/// `starts_on`. `into_webm` says whether the output is a WebM file that
/// keeps the track
pub(super) fn edited<'p>(
    current: Option<&Intents>,
    track: TrackRef,
    reads: &dyn Fn(&VideoIntents) -> Option<Cow<'p, MediaInfo>>,
    files: &HdrMetadataFiles,
    edit: VideoEdit,
    starts_on: &EncodeOnPick,
    into_webm: bool,
) -> Intents {
    let mut video = current
        .and_then(Intents::video)
        .cloned()
        .unwrap_or_default();
    let Some(probe) = reads(&video) else {
        return Intents::Video(video);
    };
    let probe = &*probe;
    let Some(probed) = probe.video(track.id) else {
        return Intents::Video(video);
    };
    let starts_encode = matches!(edit, VideoEdit::Encode(true) | VideoEdit::Codec(..));
    let picks_encoder = matches!(edit, VideoEdit::EncodeOn(..));
    let encode_before = video.encode.clone();
    let allowed_before = encode_allows_metadata_changes(probed, Some(&video), &probe.container);
    // the output's codec, whose targets leave out MEL in AV1. The Dolby
    // Vision edits leave the encode as it is
    let codec_before = output_codec(probed, encode_before.as_ref());

    match edit {
        // one of many tracks that are switched on together may be on
        VideoEdit::Encode(true) if video.encode.is_some() => {}
        VideoEdit::Encode(on) => {
            video.encode = on.then(|| video_encode::starting_encode(starts_on));
        }
        VideoEdit::EncodeOn(pick, shown_start) => with_encode(&mut video, |encode| {
            if encode.encoder != pick.encoder || !pick.encodes(encode.codec) {
                *encode = video_encode::restart_at_encoder(encode, &pick);
            } else if let Some(start) = pick.quality_start(encode.codec)
                && Some(start) != shown_start
            {
                // a GPU with another start reads the quality on another
                // scale. VA-API on an Intel GPU reads it as Quick Sync's ICQ
                encode.settings.set_quality(start);
            }
        }),
        VideoEdit::Codec(codec, quality_start) => with_encode(&mut video, |encode| {
            // a pick of the codec that is set keeps its quality and preset
            if encode.codec != codec {
                *encode = video_encode::restart_at_codec(encode, codec, quality_start);
            }
        }),
        VideoEdit::Quality(quality) => {
            with_encode(&mut video, |encode| encode.settings.set_quality(quality));
        }
        VideoEdit::Preset(preset) => {
            with_encode(&mut video, |encode| {
                encode.settings.set_preset(Some(preset))
            });
        }
        VideoEdit::Expert(on, quality_start) => with_encode(&mut video, |encode| {
            if matches!(encode.settings, EncoderSettings::Expert { .. }) == on {
                return;
            }

            encode.settings = match on {
                true => EncoderSettings::expert(encode.parameters()),
                false => video_encode::starting_settings(encode, quality_start),
            };
        }),
        // a pick still in flight when the encoder or the codec changed is
        // dropped, so no level is left that the encode refuses
        VideoEdit::Parallelism(level) => with_encode(&mut video, |encode| {
            if encode.encoder.takes_parallelism(encode.codec) {
                encode.settings.set_parallelism(level);
            }
        }),
        VideoEdit::CropSide(side, pixels) => with_encode(&mut video, |encode| {
            let crop = video_encode::with_crop_side(encode.crop, side, pixels);
            video_encode::set_crop(encode, crop, probed);
        }),
        VideoEdit::CropSideOf(size, side, pixels) => with_encode(&mut video, |encode| {
            if probed.shown_size() == size {
                let crop = video_encode::with_crop_side(encode.crop, side, pixels);
                video_encode::set_crop(encode, crop, probed);
            }
        }),
        VideoEdit::Crop(crop) => with_encode(&mut video, |encode| {
            video_encode::set_crop(encode, crop, probed);
        }),
        VideoEdit::Scale(scale) => with_encode(&mut video, |encode| match scale {
            Some(fit) => video_encode::set_scale(encode, fit, probed),
            None => encode.scale = None,
        }),
        VideoEdit::ScaleWidth(width) => with_encode(&mut video, |encode| {
            let fit = ScaleToFit {
                width: width.into(),
                ..video_encode::size_fields(encode, probed)
            };
            video_encode::set_scale(encode, fit, probed);
        }),
        VideoEdit::ScaleHeight(height) => with_encode(&mut video, |encode| {
            let fit = ScaleToFit {
                height: height.into(),
                ..video_encode::size_fields(encode, probed)
            };
            video_encode::set_scale(encode, fit, probed);
        }),
        VideoEdit::BakeFel(on) => with_encode(&mut video, |encode| {
            encode.fel = Some(if on {
                FelUse::Composed
            } else {
                FelUse::BaseLayer
            });
        }),
        // A track with no RPUs, no HDR10+ and a picture that cannot be
        // measured is set to its own RPUs anyway. Validation refuses that
        // set until a file is picked. The target is the source's first that
        // is not `Removed`. `Keep` is last, so a source with nothing to
        // convert starts at `Keep`
        VideoEdit::DolbyVision(on) => {
            video.dolby_vision = on.then(|| {
                let own = written_stream_targets(probed, &RpuSource::Track, files, codec_before);
                let source = if !own.is_empty() {
                    RpuSource::Track
                } else if hdr10plus_present(track, probe) {
                    RpuSource::Hdr10Plus {
                        peak: PeakSource::default(),
                        file: None,
                    }
                } else if hdr10plus_measurable(track, probe) {
                    RpuSource::MeasuredHdr10Plus {
                        peak: PeakSource::MEASUREMENT_DEFAULT,
                    }
                } else {
                    RpuSource::Track
                };
                let targets = written_stream_targets(probed, &source, files, codec_before);
                DolbyVision {
                    target: first_target(&targets),
                    source,
                    ..DolbyVision::default()
                }
            });
        }
        VideoEdit::RpuSource(source) => with_dolby_vision(&mut video, |dv| {
            dv.source = match source {
                RpuSourceChoice::Track => RpuSource::Track,
                RpuSourceChoice::Generated => RpuSource::Hdr10Plus {
                    peak: peak_for_hdr10plus(&dv.source),
                    file: None,
                },
                RpuSourceChoice::GeneratedMeasured => RpuSource::MeasuredHdr10Plus {
                    peak: peak_for_measurement(&dv.source),
                },
                RpuSourceChoice::File | RpuSourceChoice::GeneratedFile => return,
            };
            match_target_to_source(dv, probed, files, codec_before);
        }),
        VideoEdit::FilePicked(HdrFilePurpose::Rpu, path) => with_dolby_vision(&mut video, |dv| {
            dv.source = RpuSource::File(path);
            match_target_to_source(dv, probed, files, codec_before);
        }),
        VideoEdit::FilePicked(HdrFilePurpose::Generate, path) => {
            with_dolby_vision(&mut video, |dv| {
                dv.source = RpuSource::Hdr10Plus {
                    peak: peak_for_hdr10plus(&dv.source),
                    file: Some(path),
                };
                match_target_to_source(dv, probed, files, codec_before);
            })
        }
        VideoEdit::FilePicked(HdrFilePurpose::Hdr10Plus, path) => {
            video.hdr10plus = Some(Hdr10Plus::File(path));
        }
        VideoEdit::FileRead(path) => with_dolby_vision(&mut video, |dv| {
            if dv.source.file() == Some(path.as_path()) {
                match_target_to_source(dv, probed, files, codec_before);
            }
        }),
        VideoEdit::Peak(peak) => with_dolby_vision(&mut video, |dv| {
            if let RpuSource::Hdr10Plus { peak: set, .. }
            | RpuSource::MeasuredHdr10Plus { peak: set } = &mut dv.source
            {
                *set = peak;
            }
        }),
        // On a track whose frames carry no HDR10+, a drop is refused until a
        // file is picked. A measurement needs no file
        VideoEdit::Hdr10Plus(on) => {
            video.hdr10plus = on.then(|| {
                if !hdr10plus_present(track, probe) && hdr10plus_measurable(track, probe) {
                    Hdr10Plus::Measured
                } else {
                    Hdr10Plus::Drop
                }
            });
        }
        VideoEdit::MeasureHdr10Plus => {
            if hdr10plus_measurable(track, probe) {
                video.hdr10plus = Some(Hdr10Plus::Measured);
            }
        }
        VideoEdit::DropAllHdr10Plus(on) => {
            let drops = video.hdr10plus == Some(Hdr10Plus::Drop);
            if hdr10plus_present(track, probe) && on != drops {
                video.hdr10plus = on.then_some(Hdr10Plus::Drop);
            }
        }
        VideoEdit::MeasureMissingHdr10Plus(on) => {
            if !hdr10plus_present(track, probe) && hdr10plus_measurable(track, probe) {
                video.hdr10plus = on.then_some(Hdr10Plus::Measured);
            }
        }
        // `Removed` drops the RPU, so the edits go with it
        VideoEdit::Target(target) => with_dolby_vision(&mut video, |dv| {
            dv.target = target;
            if target == DvTarget::Removed {
                (dv.active_area, dv.level6, dv.cm_version) = (None, None, None);
            }
        }),
        VideoEdit::Area(area) => with_dolby_vision(&mut video, |dv| {
            dv.active_area = match area {
                Area::Keep => None,
                Area::Crop => Some(ActiveArea::Crop),
                // the offsets start at the RPU's own
                Area::Offsets => Some(offsets(area_of(dv, probed, files))),
            };
        }),
        VideoEdit::Offset(side, value) => with_dolby_vision(&mut video, |dv| {
            let mut all = area_of(dv, probed, files);
            all[side as usize] = value;
            dv.active_area = Some(offsets(all));
        }),
        // an L6 edit starts at the values the RPUs carry, else at those the
        // track's HDR10 metadata gives
        VideoEdit::Level6(on) => with_dolby_vision(&mut video, |dv| {
            dv.level6 =
                on.then(|| level6_of(dv, probed, files).unwrap_or_else(|| probed.partial_level6()));
        }),
        VideoEdit::Luminance(field, value) => with_dolby_vision(&mut video, |dv| {
            let mut l6 = dv.level6.unwrap_or_default();
            *match field {
                Luminance::Max => &mut l6.max_display_mastering_luminance,
                Luminance::Min => &mut l6.min_display_mastering_luminance,
                Luminance::Cll => &mut l6.max_content_light_level,
                Luminance::Fall => &mut l6.max_frame_average_light_level,
            } = value;
            dv.level6 = Some(l6);
        }),
        VideoEdit::CmVersion(on) => {
            with_dolby_vision(&mut video, |dv| {
                dv.cm_version = on.then_some(CmVersion::V29)
            });
        }
    }

    // a picked encoder without the encode's codec restarts the encode at
    // HEVC. The Dolby Vision set then follows it as it follows a new encode
    let codec_of = |encode: Option<&VideoEncode>| encode.map(|encode| encode.codec);
    let restarts_codec =
        picks_encoder && codec_of(encode_before.as_ref()) != codec_of(video.encode.as_ref());
    // a bake that starts on an MP4 track the carry refuses lets the
    // metadata change again. The Dolby Vision set then follows the encode
    // as it follows a new one
    let edited = reads(&video);
    let read = (edited.as_deref()).and_then(|probe| Some((probe.video(track.id)?, probe)));
    let (probed_now, probe_now) = read.unwrap_or((probed, probe));
    let allowed = encode_allows_metadata_changes(probed_now, Some(&video), &probe_now.container);
    let reopens_metadata = !allowed_before && allowed;
    match_dolby_vision_to_encode(
        &mut video,
        probed_now,
        &probe_now.container,
        files,
        starts_encode || restarts_codec || reopens_metadata,
        into_webm,
    );
    match_hdr10plus_to_bake(&mut video, probed, &probe.container, encode_before.as_ref());
    // the pane leaves out the sections beside an encode that keeps the
    // metadata from changing, and their sets go with them
    if !allowed {
        (video.dolby_vision, video.hdr10plus) = (None, None);
    }

    Intents::Video(video)
}

/// Match the HDR10+ section to a bake that starts or stops measuring.
/// `encode_before` is the track's encode before the edit.
/// `bake_measures_hdr10plus` says whether an encode's bake measures the
/// composed picture. A bake that starts measuring sets an unset section
/// to `Measured`. A bake that stops measuring sets a `Measured` section
/// back to `None`. `None` keeps the track's own HDR10+. A section set to
/// anything else stays
fn match_hdr10plus_to_bake(
    video: &mut VideoIntents,
    probed: &VideoTrack,
    container: &ContainerInfo,
    encode_before: Option<&VideoEncode>,
) {
    let bake_measures = |encode: Option<&VideoEncode>| {
        encode.is_some_and(|encode| bake_measures_hdr10plus(encode, probed, container))
    };
    match (
        bake_measures(encode_before),
        bake_measures(video.encode.as_ref()),
    ) {
        (false, true) if video.hdr10plus.is_none() => video.hdr10plus = Some(Hdr10Plus::Measured),
        (true, false) if video.hdr10plus == Some(Hdr10Plus::Measured) => video.hdr10plus = None,
        _ => {}
    }
}

/// Make the target of the Dolby Vision set one that the track's encode
/// and the output allow. A target that the encode rules out is replaced by
/// the first target the section offers, `Removed` aside. A WebM output
/// takes no RPUs into an AV1 track, so a set there becomes a removal. When
/// `starts_encode` is set, a track without a set gets one. Without that
/// set, the track's own RPUs would be kept as they are. An encode into WebM
/// needs none, since it leaves those RPUs out itself. `into_webm` says
/// whether the output is a WebM file that keeps the track
fn match_dolby_vision_to_encode(
    video: &mut VideoIntents,
    probed: &VideoTrack,
    container: &ContainerInfo,
    files: &HdrMetadataFiles,
    starts_encode: bool,
    into_webm: bool,
) {
    let set = video.dolby_vision.as_ref();
    if set.is_none() && !starts_encode {
        return;
    }
    let source = set.map_or(&RpuSource::Track, |dv| &dv.source);
    let target = set.map_or(DvTarget::Keep, |dv| dv.target);
    if set.is_some() && webm_rules_out(target, probed, Some(video), into_webm) {
        video.dolby_vision = Some(DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        });
        return;
    }

    if !encode_rules_out(source, target, probed, Some(video), container, into_webm) {
        return;
    }

    let offered = offered_targets(probed, Some(video), source, container, files, into_webm);
    let set = video.dolby_vision.get_or_insert_with(DolbyVision::default);
    set.target = first_target(&offered);
}

/// Match the Dolby Vision set of `track`, a track of `probe`, to an output
/// that went into WebM or out of it. `into_webm` says whether the output is
/// now a WebM file that keeps the track. A target the encode rules out is
/// replaced. An encode without a set gets the one it needs, as an encode
/// that starts does. `files` holds what each picked file was read to hold
pub(super) fn match_dolby_vision_to_output(
    video: &mut VideoIntents,
    probe: &MediaInfo,
    track: TrackRef,
    files: &HdrMetadataFiles,
    into_webm: bool,
) {
    let Some(probed) = probe.video(track.id) else {
        return;
    };
    let starts_encode = video.encode.is_some() && video.dolby_vision.is_none();

    match_dolby_vision_to_encode(
        video,
        probed,
        &probe.container,
        files,
        starts_encode,
        into_webm,
    );
}

/// The targets the Dolby Vision section offers for RPUs from `source`.
/// `video` holds the track's intents. The targets that the track's encode
/// or a WebM output rules out are left out. `into_webm` says whether the
/// output is a WebM file that keeps the track
fn offered_targets(
    probed: &VideoTrack,
    video: Option<&VideoIntents>,
    source: &RpuSource,
    container: &ContainerInfo,
    files: &HdrMetadataFiles,
    into_webm: bool,
) -> Vec<DvTarget> {
    let codec = output_codec(probed, video.and_then(|set| set.encode.as_ref()));
    let mut targets = written_stream_targets(probed, source, files, codec);
    targets.retain(|&target| {
        !encode_rules_out(source, target, probed, video, container, into_webm)
            && !webm_rules_out(target, probed, video, into_webm)
    });

    targets
}

/// What the Dolby Vision section of `probed` shows and offers. `container`
/// is the file the track is in. `video` holds the track's intents. `files`
/// holds what each picked file was read to hold. `written_into` is the file
/// that holds the output's copy of the track. `into_webm` says whether the
/// container keeps the track in a WebM file, parked or not
/// (`Edits::keeps_in_webm`). `rpu_sources` are the RPU sources the track
/// offers
fn dolby_vision_facts(
    probed: &VideoTrack,
    container: &ContainerInfo,
    video: Option<&VideoIntents>,
    files: &HdrMetadataFiles,
    written_into: WrittenInto,
    into_webm: bool,
    rpu_sources: Vec<RpuSourceChoice>,
) -> dolby_vision::Facts {
    let set = video.and_then(|v| v.dolby_vision.clone());
    let set = set.unwrap_or_default();
    let (_, start_profile) = starting_rpu(&set, probed, files);
    let codec = output_codec(probed, video.and_then(|v| v.encode.as_ref()));
    let offered = offered_targets(probed, video, &set.source, container, files, into_webm);
    let kept_as = kept_rpus(&set, probed, files, codec);
    let name = |target: DvTarget| target.output_name(start_profile, codec, probed);
    let into_av1 = codec == Some(VideoCodec::Av1);
    let ipt = ipt_picture(probed).is_some();
    let choice = |target| {
        let hint = dolby_vision::target_hint(target, into_av1, ipt);
        dolby_vision::TargetChoice::new(target, &offered, kept_as, name, hint)
    };
    // a track without intents may still gain a record
    let unset = VideoIntents::default();
    let intents = video.unwrap_or(&unset);

    dolby_vision::Facts {
        from: probed.hdr.dolby_vision_profile(),
        enhancement: probed.rpu.and_then(|rpu| rpu.enhancement),
        change: dolby_vision_change(intents, probed, container, files, written_into),
        rpu_sources,
        targets: offered.iter().map(|&target| choice(target)).collect(),
        target: choice(set.target),
        rpus: shown_rpus(set, probed, files),
    }
}

/// What the rows of the RPUs show of `set`, the Dolby Vision set of `video`
fn shown_rpus(
    set: DolbyVision,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
) -> dolby_vision::ShownRpus {
    let (rpu, start_profile) = starting_rpu(&set, video, files);

    dolby_vision::ShownRpus {
        active_area: rpu.and_then(|rpu| rpu.active_area),
        level6: level6_of(&set, video, files),
        // a generated RPU is CM v4.0
        cm_v40: rpu.map_or(start_profile.is_some(), |rpu| rpu.dm_version == 2),
        set,
    }
}

/// Apply `edit` to the Dolby Vision set. A section that is off has none,
/// and its controls are not drawn
fn with_dolby_vision(video: &mut VideoIntents, edit: impl FnOnce(&mut DolbyVision)) {
    if let Some(dv) = video.dolby_vision.as_mut() {
        edit(dv);
    }
}

/// Apply `edit` to the encode. A section that is off has none, and its
/// controls are not drawn
fn with_encode(video: &mut VideoIntents, edit: impl FnOnce(&mut VideoEncode)) {
    if let Some(encode) = video.encode.as_mut() {
        edit(encode);
    }
}

/// The first of `targets` that is not `Removed`. `Removed` when it is the
/// only one. `Keep` when there is none
fn first_target(targets: &[DvTarget]) -> DvTarget {
    let not_removed = (targets.iter().copied()).find(|target| *target != DvTarget::Removed);

    not_removed.or(targets.first().copied()).unwrap_or_default()
}

/// Make the target one the RPU source allows, after the source changed or
/// its file was read. The output's copy of the track is of `codec`
fn match_target_to_source(
    dv: &mut DolbyVision,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
    codec: Option<VideoCodec>,
) {
    let targets = written_stream_targets(video, &dv.source, files, codec);
    if !targets.is_empty() && !targets.contains(&dv.target) {
        dv.target = first_target(&targets);
    }
}

/// The peak of RPUs generated from the track's HDR10+ or a JSON, after a
/// change from `source`. A change between those two keeps the peak. Other
/// sources give the default
fn peak_for_hdr10plus(source: &RpuSource) -> PeakSource {
    match source {
        RpuSource::Hdr10Plus { peak, .. } => *peak,
        RpuSource::Track | RpuSource::File(_) | RpuSource::MeasuredHdr10Plus { .. } => {
            PeakSource::default()
        }
    }
}

/// The peak of RPUs generated from a measurement, after a change from
/// `source`. A measurement keeps its own peak. Other sources give
/// `PeakSource::MEASUREMENT_DEFAULT`
fn peak_for_measurement(source: &RpuSource) -> PeakSource {
    match source {
        RpuSource::MeasuredHdr10Plus { peak } => *peak,
        RpuSource::Track | RpuSource::File(_) | RpuSource::Hdr10Plus { .. } => {
            PeakSource::MEASUREMENT_DEFAULT
        }
    }
}

/// Whether the frames of `track` carry HDR10+ metadata
fn hdr10plus_present(track: TrackRef, probe: &MediaInfo) -> bool {
    offers(track, probe)
        .iter()
        .any(|offer| matches!(offer, Offer::Hdr10Plus { present: true, .. }))
}

/// Whether the picture of `track` can be measured for HDR10+
fn hdr10plus_measurable(track: TrackRef, probe: &MediaInfo) -> bool {
    offers(track, probe)
        .iter()
        .any(|offer| matches!(offer, Offer::Hdr10Plus { measurable, .. } if *measurable))
}

/// What an encode of `track` starts from when it does not say. `None` for
/// a track without both layers, for a MEL, and for a track offered no encode
fn fel_default_of(track: TrackRef, probe: &MediaInfo) -> Option<FelUse> {
    offers(track, probe).iter().find_map(|offer| match offer {
        Offer::VideoEncode { fel_default, .. } => *fel_default,
        _ => None,
    })
}

/// The offsets an edit starts from: the set's own, else those of the RPU
/// the pass starts from, else zeros
fn area_of(dv: &DolbyVision, video: &VideoTrack, files: &HdrMetadataFiles) -> [u16; 4] {
    match dv.active_area {
        Some(area) => area.offsets(),
        None => (starting_rpu(dv, video, files).0)
            .and_then(|rpu| rpu.active_area)
            .unwrap_or_default(),
    }
}

/// The L6 values the RPUs carry before an edit: those of the RPU the pass
/// starts from, or for generated RPUs the track's HDR10 metadata
fn level6_of(dv: &DolbyVision, video: &VideoTrack, files: &HdrMetadataFiles) -> Option<Level6> {
    match dv.source {
        RpuSource::Hdr10Plus { .. } | RpuSource::MeasuredHdr10Plus { .. } => video.level6(),
        RpuSource::Track | RpuSource::File(_) => {
            starting_rpu(dv, video, files).0.and_then(|rpu| rpu.level6)
        }
    }
}

fn offsets([left, right, top, bottom]: [u16; 4]) -> ActiveArea {
    ActiveArea::Offsets {
        left,
        right,
        top,
        bottom,
    }
}

/// What an edit in the PROCESSING pane reaches
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// One track, kept or not, from its row's gear
    Track(TrackRef),
    /// Every kept track of the class, from its section's gear
    Class(TrackKind),
}

impl Scope {
    /// The tracks an edit here reaches, in output order
    pub(super) fn tracks(self, spec: &RemuxSpec) -> Vec<TrackRef> {
        match self {
            Scope::Track(track) => vec![track],
            Scope::Class(kind) => kept(spec, kind),
        }
    }
}

impl From<TrackRef> for Scope {
    fn from(track: TrackRef) -> Scope {
        Scope::Track(track)
    }
}

/// The kept tracks of `kind`, in output order
fn kept(spec: &RemuxSpec, kind: TrackKind) -> Vec<TrackRef> {
    spec.tracks
        .iter()
        .filter(|t| t.kind == kind)
        .map(TrackSelection::track_ref)
        .collect()
}

/// Whether the section of `kind` gets a gear of its own: two kept tracks
/// or more, and a transform one edit can set on all of them
pub(super) fn class_wide(spec: &RemuxSpec, sources: &[MediaInfo], kind: TrackKind) -> bool {
    let kept = kept(spec, kind);
    kept.len() >= 2 && !class_offers(&kept, sources).is_empty()
}

/// The open PROCESSING pane: what it edits, and the text typed into its
/// fields, which the spec has no place for
#[derive(Debug)]
pub struct Pane {
    pub(super) scope: Scope,
    pub(super) drafts: SyncDrafts,
    /// The field of the line of parameters, while the pane's track has an
    /// encode in expert mode
    pub(super) line: Option<LineField>,
}

impl Pane {
    pub(super) fn new(scope: Scope) -> Pane {
        Pane {
            scope,
            drafts: SyncDrafts::default(),
            line: None,
        }
    }

    /// Makes the field of the line follow the encode of the pane's track
    /// in `edits` (`video_encode::line_field`)
    pub(super) fn follow_the_line(&mut self, edits: &Edits) {
        self.line = match self.scope {
            Scope::Track(track) => video_encode::line_field(self.line.take(), edits, track),
            Scope::Class(_) => None,
        };
    }
}

/// What the app checks of the file while its pane is edited
#[derive(Debug, Clone, Copy)]
pub struct CheckFacts<'a> {
    /// The file's crop detections that are running, or that ended without
    /// a crop, by track
    pub crop_detections: &'a HashMap<TrackRef, CropDetection>,
    /// The trial of the file's lines of parameters
    pub line_trial: Option<&'a LineTrial>,
}

/// What the app holds for every file, and the pane's pickers offer
#[derive(Debug, Clone, Copy)]
pub struct PickFacts<'a> {
    pub decode_on: DecodeOnFacts<'a>,
    pub encode_on: EncodeOnFacts<'a>,
    /// The saved sets of every encoder, as the store last gave them
    pub saved_sets: &'a SavedSets,
}

/// The right pane while a track or a class is being edited: `‹ Back · #0
/// VIDEO · PROCESSING` or `‹ Back · all SUBTITLES · PROCESSING`, then
/// every transform it is offered, in one frame. A video pane ends with the
/// `Decode on` picker in a frame of its own. The pane of a video track that
/// is offered an encode also has the `Encode on` picker in that frame
pub fn processing<'a>(
    pane: &'a Pane,
    context: &'a PlanContext,
    edits: &'a Edits,
    checks: CheckFacts<'_>,
    picks: PickFacts<'_>,
    focus: &Focus,
) -> Element<'a, Message> {
    let CheckFacts {
        crop_detections,
        line_trial,
    } = checks;
    let PickFacts {
        decode_on,
        encode_on,
        saved_sets,
    } = picks;
    let PlanContext { sources, files, .. } = context;
    let spec = &edits.spec;
    let tracks = pane.scope.tracks(spec);
    let (subject, name, kind, offered) = match pane.scope {
        Scope::Track(track) => {
            let kind = (spec.tracks.iter().chain(&edits.parked))
                .find(|t| t.track_ref() == track)
                .map(|t| t.kind);
            let name = kind.map_or_else(|| "TRACK".to_owned(), |k| k.to_string().to_uppercase());
            let offered = (sources.get(track.source))
                .map(|probe| offers(track, probe))
                .unwrap_or_default();
            (format!("#{track}"), name, kind, offered)
        }
        Scope::Class(kind) => {
            let name = class_name(kind).to_owned();
            (
                "all".to_owned(),
                name,
                Some(kind),
                class_offers(&tracks, sources),
            )
        }
    };
    let heading = heading(Some(subject), name, kind, focus);

    let offers_encode = (offered.iter()).any(|offer| matches!(offer, Offer::VideoEncode { .. }));
    let inputs = SectionInputs {
        pane,
        spec,
        kept_in_webm: &edits.kept_in_webm,
        tracks: &tracks,
        sources,
        context,
        files,
        crop_detections,
        encode_on,
        line: pane.line.as_ref(),
        line_trial,
        saved_sets,
        focus,
    };
    let sections = offered.into_iter();
    let sections = sections.filter_map(|offer| widget(inputs, offer));

    let mut body = column![heading, sections_panel(sections)].spacing(12);
    if kind == Some(TrackKind::Video) {
        let mut pickers = column![decode_on_picker(focus, FocusArea::Right, decode_on)].spacing(8);
        // a class pane has no track to encode. A bare HEVC stream is
        // offered no encode
        if let Scope::Track(track) = pane.scope
            && offers_encode
        {
            let encode = spec.transform(track).and_then(Intents::video_encode);
            let encodes = [encode.as_ref()];
            pickers = pickers.push(encode_on_picker(focus, track, &encodes, encode_on));
        }

        body = body.push(panel(section(pickers, true)));
    }

    body.into()
}

/// `‹ Back · #0 VIDEO · PROCESSING`, where `subject` is the `#0`, and `name`
/// that of the class `kind`
fn heading<'a>(
    subject: Option<String>,
    name: String,
    kind: Option<TrackKind>,
    focus: &Focus,
) -> Element<'a, Message> {
    let subject = subject.map(|subject| {
        mono(subject)
            .size(theme::text::SMALL)
            .style(theme::text::color(|t| t.accent))
    });

    row![back(focus), dot()]
        .push(subject)
        .push(label(name).style(theme::text::class(kind)))
        .push(dot())
        .push(label("PROCESSING".to_owned()).style(theme::text::dim))
        .spacing(6)
        .align_y(Center)
        .into()
}

/// The frame of `sections`, with a hairline between them
fn sections_panel<'a>(
    sections: impl Iterator<Item = Element<'a, Message>>,
) -> Element<'a, Message> {
    let lines = sections.flat_map(|section| [section, hairline(|t| t.border)]);
    let mut lines: Vec<Element<'a, Message>> = lines.collect();
    lines.pop();

    panel(column(lines))
}

/// A frame of the pane. It holds the sections, or the `Decode on` and
/// `Encode on` pickers
fn panel<'a>(body: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(body)
        .padding(1)
        .style(theme::container::panel)
        .into()
}

/// A transform's first line: its switch, its name, its summary, and the
/// control at its end. That control is the pill that extracts what the
/// transform edits, or the encode's `copy-plus`
fn header<'a>(
    focus: &Focus,
    id: Id,
    name: &'static str,
    on: bool,
    toggle: impl Fn(bool) -> Message + 'a,
    summary: String,
    action: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    header_line(
        Some(switch(focus, id, on, toggle)),
        name,
        on,
        summary,
        action,
    )
}

/// A switch at the size of a section header's. The keys reach it as stop
/// `id`
fn switch<'a>(
    focus: &Focus,
    id: Id,
    on: bool,
    toggle: impl Fn(bool) -> Message + 'a,
) -> Element<'a, Message> {
    let switch = toggler(on)
        .on_toggle(toggle)
        .size(14)
        .style(theme::toggler::switch);

    focus.control(FocusArea::Right, id, switch)
}

/// A switch that is off and cannot be turned on. The keys pass over it
fn dead_switch<'a>() -> Element<'a, Message> {
    toggler(false).size(14).style(theme::toggler::switch).into()
}

/// The first line of a transform that cannot be off. It shows the
/// transform's name and its summary. It has no switch
fn switchless_header<'a>(name: &'static str, summary: String) -> Element<'a, Message> {
    header_line(None, name, true, summary, None)
}

fn header_line<'a>(
    switch: Option<Element<'a, Message>>,
    name: &'static str,
    on: bool,
    summary: String,
    action: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let name = text(name)
        .font(theme::font::UI_SEMIBOLD)
        .style(theme::text::name(on));
    // a summary that wraps breaks before its arrow, not after it
    let summary = mono(summary.replace("→ ", "→\u{a0}"))
        .size(theme::text::SMALL)
        .style(theme::text::lit(on))
        .wrapping(Wrapping::WordOrGlyph)
        .width(Fill)
        .align_x(iced::alignment::Horizontal::Right);

    row(switch)
        .push(name)
        .push(summary)
        .extend(action)
        .spacing(8)
        .align_y(Center)
        .into()
}

/// The header's extract pill for the track's `subject`, in the video
/// class's colour. It is offered while the output carries the metadata,
/// and stays while set so it can be cleared. Hovering it shows `hint`
fn metadata_pill<'a>(
    focus: &Focus,
    id: Id,
    spec: &RemuxSpec,
    subject: ExtractRef,
    carried: bool,
    message: Message,
    hint: &'static str,
) -> Option<Element<'a, Message>> {
    let set = spec.extracts.iter().any(|e| e.subject() == subject);

    (carried || set).then(|| {
        let pill = extract_pill(Section::Tracks(Some(TrackKind::Video)), set, message);
        focus.control(FocusArea::Right, id, widgets::hinted(pill, hint))
    })
}

/// A picked file's name, for the line under its picker, and a strip with
/// the reason when the file could not be read. A file that `files` does
/// not hold yet is being read.
fn picked_file<'a>(
    path: &Path,
    files: &HdrMetadataFiles,
) -> (Element<'a, Message>, Option<Element<'a, Message>>) {
    // a narrow pane breaks the name rather than cut it off
    let name = mono(short_name(path, 32))
        .size(theme::text::SMALL)
        .style(theme::text::dim)
        .wrapping(Wrapping::Glyph);

    match files.get(path) {
        None => {
            let reading = row![widgets::spinner(10.0, true), name]
                .spacing(6)
                .align_y(Center);
            (reading.into(), None)
        }
        Some(Err(error)) => {
            let failure = widgets::strip(error.to_string(), Tone::Danger);
            (name.into(), Some(failure))
        }
        Some(Ok(_)) => (name.into(), None),
    }
}

fn section<'a>(body: impl Into<Element<'a, Message>>, on: bool) -> Element<'a, Message> {
    container(body)
        .width(Fill)
        .padding([10, 12])
        .style(theme::container::transform(on))
        .into()
}

/// A control with the name of what it sets on its left. Hovering the name
/// shows `hint`, when there is one
fn labelled<'a>(
    name: &'static str,
    hint: Option<&'static str>,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let name = control_name(name).width(LABEL_WIDTH);
    let name = match hint {
        Some(hint) => widgets::hinted(name, hint),
        None => name.into(),
    };

    row![name, control.into()].spacing(8).align_y(Center).into()
}

/// A line under a labelled control, in line with the controls
fn indented<'a>(line: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    row![space().width(LABEL_WIDTH), line.into()]
        .spacing(8)
        .align_y(Center)
        .into()
}

/// Wide enough for the longest name, `Active area`
const LABEL_WIDTH: f32 = 76.0;
/// Between a refusal's glyph and its label
const REFUSAL_SPACING: f32 = 6.0;

/// A refusal under a picker: the refused glyph and `label`, with `reason`
/// in its tooltip
fn refusal_line<'a>(label: String, reason: String) -> Element<'a, Message> {
    let glyph_width = widgets::text_width(
        &theme::icon::REFUSED.to_string(),
        theme::font::ICON,
        theme::text::SMALL,
    );
    responsive(move |size| {
        let room = size.width - glyph_width - REFUSAL_SPACING;
        let cut = widgets::cut_mono(&label, room, theme::text::SMALL);
        // a cut label shows whole in the tooltip, above the reason
        let tip = match cut {
            Some(_) => format!("{label}\n{reason}"),
            None => reason.clone(),
        };
        let glyph = theme::icon::glyph(theme::icon::REFUSED)
            .size(theme::text::SMALL)
            .style(theme::text::warning);
        let label = mono(cut.unwrap_or_else(|| label.clone()))
            .size(theme::text::SMALL)
            .style(theme::text::warning);
        let entry = row![glyph, label].spacing(REFUSAL_SPACING).align_y(Center);

        widgets::hinted(entry, tip)
    })
    .height(Shrink)
    .into()
}

/// The refusal lines under a picker, in one warning strip. `None` without
/// a line
fn refusals<'a>(
    lines: impl IntoIterator<Item = Element<'a, Message>>,
) -> Option<Element<'a, Message>> {
    let lines: Vec<Element<'a, Message>> = lines.into_iter().collect();
    if lines.is_empty() {
        return None;
    }

    let lines = column(lines).spacing(4);

    Some(widgets::strip_with(lines.into(), |t| t.warning, [6, 10]))
}

/// A control with the name of what it sets above it. The control gets the
/// frame's whole width. Hovering the name shows `hint`
fn labelled_above<'a>(
    name: &'static str,
    hint: &'static str,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    column![widgets::hinted(control_name(name), hint), control.into()]
        .spacing(4)
        .into()
}

/// The value every item has, when they all have the same one
fn alike<T: PartialEq>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let first = values.next()?;
    values.all(|v| v == first).then_some(first)
}

/// The entries of `offered`, a list for each track, that every list has
fn offered_to_all<T: PartialEq>(offered: impl IntoIterator<Item = Vec<T>>) -> Vec<T> {
    let mut lists = offered.into_iter();
    let mut entries = lists.next().unwrap_or_default();
    for list in lists {
        entries.retain(|entry| list.contains(entry));
    }

    entries
}

/// What a control shows for tracks that do not have the same value
const MIXED: &str = "mixed";

/// The dim name of what a control sets
fn control_name<'a>(name: &'static str) -> text::Text<'a, Theme> {
    text(name)
        .size(theme::text::SMALL)
        .style(theme::text::dim)
        .wrapping(Wrapping::None)
}

/// A picker as wide as its line. The keys reach it as stop `id`, and pick
/// from `options` as the pointer does
fn picker<'a, 'f, T>(
    focus: &'f Focus,
    id: Id,
    options: Vec<T>,
    chosen: Option<T>,
    on_pick: impl Fn(T) -> Message + 'a,
) -> Picker<'a, 'f, T, Message> {
    widgets::picker(focus, (FocusArea::Right, id), options, chosen, on_pick)
}

/// A typed number. An empty field is zero
fn typed_number(s: &str) -> Option<u16> {
    if s.is_empty() {
        Some(0)
    } else {
        s.parse().ok()
    }
}

/// A value the track has now
fn fact<'a>(s: String) -> Element<'a, Message> {
    mono(s)
        .size(theme::text::SMALL)
        .style(theme::text::dim)
        .into()
}

/// A field for a number. An empty field is 0, and 0 shows as an empty
/// field over a dim `0`. A cleared field then stays empty, and the next
/// digit typed is the number's first. A value that does not parse leaves
/// the field as it was. `value` is `None` for tracks whose values differ
fn number_input<'a>(
    value: Option<u16>,
    mixed: &'static str,
    on: impl Fn(u16) -> Message + 'a,
) -> TextInput<'a, Message, Theme> {
    let (shown, under) = match value {
        Some(0) => (String::new(), "0"),
        Some(value) => (value.to_string(), "0"),
        None => (String::new(), mixed),
    };
    let typed = move |s: String| typed_number(&s).or(value).map_or(Message::NotTaken, &on);

    text_input(under, &shown)
        .on_input(typed)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::field)
}

/// A labelled field for one of a section's offsets or luminances. The keys
/// reach it as stop `id`. Hovering the label shows `hint`
fn number<'a>(
    focus: &Focus,
    id: Id,
    label: &'static str,
    hint: &'static str,
    value: impl Into<Option<u16>>,
    on: impl Fn(u16) -> Message + 'a,
) -> Element<'a, Message> {
    // one label width for every row, so the fields of two rows line up
    let label = text(label)
        .size(theme::text::MICRO)
        .style(theme::text::dim)
        .width(28)
        .align_x(Right);
    let label = widgets::hinted(label, hint);
    row![
        label,
        // four of them stand beside each other, too narrow for the word
        focus.field(FocusArea::Right, id, number_input(value.into(), "–", on))
    ]
    .spacing(4)
    .align_y(Center)
    .width(Fill)
    .into()
}

/// A field in a picker's place for a choice that only opens a file dialog.
/// The keys reach it as stop `id`
fn file_field<'a>(focus: &Focus, id: Id, label: String, pick: Message) -> Element<'a, Message> {
    let content = row![
        mono(label),
        space().width(Fill),
        theme::icon::glyph(theme::icon::FOLDER_OPEN).size(theme::text::SMALL),
    ]
    .align_y(Center);

    let field = button(content)
        .on_press(pick)
        .width(Fill)
        .padding([4, 8])
        .style(theme::button::field);

    focus.control(FocusArea::Right, id, field)
}

/// A class as its section names it
fn class_name(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Video => "VIDEO",
        TrackKind::Audio => "AUDIO",
        TrackKind::Subtitle => "SUBTITLES",
    }
}

/// What every section of the pane is built from
#[derive(Clone, Copy)]
struct SectionInputs<'a, 's> {
    pane: &'s Pane,
    spec: &'s RemuxSpec,
    /// The tracks the container keeps in a WebM file
    /// (`Edits::kept_in_webm`)
    kept_in_webm: &'s [TrackRef],
    /// The tracks in the pane's scope
    tracks: &'s [TrackRef],
    sources: &'s [MediaInfo],
    /// The sources and the files, for the MP4 answers of a track as the
    /// job reads its file (`probe_as_the_job_reads`)
    context: &'s PlanContext,
    files: &'a HdrMetadataFiles,
    crop_detections: &'s HashMap<TrackRef, CropDetection>,
    /// The survey's devices and the GPU picked for each encoder. The encode
    /// section finds its device in them
    encode_on: EncodeOnFacts<'s>,
    /// The field of the line of parameters of the track's encode, in
    /// expert mode
    line: Option<&'a LineField>,
    /// The trial of the file's lines of parameters
    line_trial: Option<&'s LineTrial>,
    /// The saved sets of every encoder
    saved_sets: &'s SavedSets,
    /// Where the keys go, for the sections' stops
    focus: &'s Focus,
}

/// Each transform draws its own widget, with whatever it needs inside.
/// Only a class-wide one is offered to a class; the rest need their track.
/// The Dolby Vision and HDR10+ sections are left out beside an encode that
/// keeps the track's metadata from changing
/// (`encode_allows_metadata_changes`). A track with both layers keeps the
/// Bake FEL row of its Dolby Vision section
fn widget<'a>(inputs: SectionInputs<'a, '_>, offer: Offer) -> Option<Element<'a, Message>> {
    let SectionInputs {
        pane,
        spec,
        kept_in_webm,
        tracks,
        sources,
        context,
        files,
        crop_detections,
        encode_on,
        line,
        line_trial,
        saved_sets,
        focus,
    } = inputs;
    let track = match pane.scope {
        Scope::Track(track) => Some(track),
        Scope::Class(_) => None,
    };
    let intents = track.and_then(|track| spec.transform(track));
    let video = intents.and_then(Intents::video);
    let probed = |track: TrackRef| {
        let probe = sources.get(track.source)?;
        Some((probe, probe.video(track.id)?))
    };
    Some(match offer {
        offer @ Offer::DolbyVision { .. } => {
            let track = track?;
            let read = probe_as_the_job_reads(spec, context, track, intents)?;
            let probe = &*read;
            let probed = probe.video(track.id)?;
            let into_webm = kept_in_webm.contains(&track);
            let takes_rpus = output_takes_written_rpus(probed, video, into_webm);
            let rpu_sources = rpu_sources(&offer, hdr10plus_present(track, probe), takes_rpus);
            let facts = dolby_vision_facts(
                probed,
                &probe.container,
                video,
                files,
                spec.written_into(track),
                into_webm,
                rpu_sources,
            );
            let fel_default = fel_default_of(track, probe);
            if !encode_allows_metadata_changes(probed, video, &probe.container) {
                let encode = video.and_then(|v| v.encode.as_ref());
                let bake_only =
                    |default| dolby_vision::bake_only_view(track, &facts, encode, default, focus);

                return fel_default.map(bake_only);
            }

            let pill = metadata_pill(
                focus,
                dolby_vision::EXTRACT,
                spec,
                ExtractRef::Rpu(track),
                carries_rpu(probed, video, &probe.container, into_webm),
                Message::ExtractRpu(track),
                "Also writes the output's RPUs to a file",
            );
            dolby_vision::view(track, facts, intents, files, pill, fel_default, focus)
        }
        Offer::Hdr10Plus {
            present,
            measurable,
        } => {
            let track = track?;
            let read = probe_as_the_job_reads(spec, context, track, intents)?;
            let probed = read.video(track.id)?;
            if !encode_allows_metadata_changes(probed, video, &read.container) {
                return None;
            }

            let facts = hdr10plus::Facts {
                present,
                measurable,
                carried: carries_hdr10plus(probed, video, &read.container),
            };
            let pill = metadata_pill(
                focus,
                hdr10plus::EXTRACT,
                spec,
                ExtractRef::Hdr10Plus(track),
                facts.carried,
                Message::ExtractHdr10Plus(track),
                "Also writes the output's HDR10+ to a JSON file",
            );
            hdr10plus::view(track, facts, intents, files, pill, focus)
        }
        Offer::AudioEncode { .. } => {
            let track = track?;
            let source = sources.get(track.source)?.audio(track.id)?;
            let encode = intents.and_then(Intents::audio_encode);
            encode::view(track, &[(source, encode)], focus)
        }
        Offer::VideoEncode { .. } => {
            let track = track?;
            let (_, probed) = probed(track)?;
            let detection = crop_detections.get(&track);
            let encode = intents.and_then(Intents::video_encode);
            let device =
                (encode.as_ref()).and_then(|encode| picked_device(encode_on, encode.encoder));
            let expert = line.map(|field| video_encode::ExpertFacts {
                line: video_encode::ShownLine {
                    field,
                    standing: field.standing(track, line_trial),
                },
                saved_sets,
                has_page: true,
            });
            let crop = encode.as_ref().map_or_else(Vec::new, |encode| {
                let picture = video_encode::Cropped {
                    source: probed,
                    crop: encode.crop,
                    detection,
                    file: String::new(),
                };
                video_encode::crop_controls(track, &[picture], focus)
            });
            video_encode::view(track, &[(probed, encode)], device, crop, expert, focus)
        }
        Offer::TrackSync { kind } => {
            let syncs: Vec<_> = (tracks.iter())
                .map(|&track| spec.transform(track).and_then(Intents::sync))
                .collect();
            sync::view(pane.scope, kind, &syncs, &pane.drafts, focus)
        }
    })
}

/// Whether the output takes RPUs that a pass writes into `probed`, a track
/// whose intents are `video`. A WebM output takes none into an AV1 track,
/// from any source. `into_webm` says whether the output is a WebM file that
/// keeps the track
fn output_takes_written_rpus(
    probed: &VideoTrack,
    video: Option<&VideoIntents>,
    into_webm: bool,
) -> bool {
    !webm_rules_out(DvTarget::Keep, probed, video, into_webm)
}

/// The RPU sources the Dolby Vision section offers, from its `offer`. The
/// track's own RPUs are offered while they have targets. RPUs are generated
/// from the track's own HDR10+ while its frames carry it (`hdr10plus`), and
/// generation allows it. `takes_rpus` says whether the output takes RPUs
/// into the track (`output_takes_written_rpus`). Without, no source is
/// offered. An offer of another kind gives none
fn rpu_sources(offer: &Offer, hdr10plus: bool, takes_rpus: bool) -> Vec<RpuSourceChoice> {
    let Offer::DolbyVision {
        targets,
        takes_rpu_file,
        generate,
        measurable,
    } = offer
    else {
        return Vec::new();
    };
    if !takes_rpus {
        return Vec::new();
    }

    let offered = [
        (RpuSourceChoice::Track, !targets.is_empty()),
        (RpuSourceChoice::File, *takes_rpu_file),
        (RpuSourceChoice::Generated, *generate && hdr10plus),
        (RpuSourceChoice::GeneratedFile, *generate),
        (RpuSourceChoice::GeneratedMeasured, *measurable),
    ];

    (offered.into_iter())
        .filter_map(|(source, offered)| offered.then_some(source))
        .collect()
}

/// `‹ Back`, to the job the pane shows otherwise
fn back<'a>(focus: &Focus) -> Element<'a, Message> {
    let back = button(
        row![
            theme::icon::glyph(theme::icon::CHEVRON_LEFT).size(theme::text::SMALL),
            text("Back")
                .size(theme::text::SMALL)
                .font(theme::font::UI_MEDIUM),
        ]
        .spacing(2)
        .align_y(Center),
    )
    .on_press(Message::Processing(None))
    .padding([2, 4])
    .style(theme::button::link);

    focus.control(FocusArea::Right, BACK, back)
}

/// A heading word, in the right pane's small semibold
fn label<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::None)
}

fn dot<'a>() -> text::Text<'a, Theme> {
    text("·").size(theme::text::SMALL).style(theme::text::dim)
}

#[cfg(test)]
mod tests {
    use super::*;
    use remuxkit_core::changes::{Change, TransformChange, changes};
    use remuxkit_core::probe::{
        BitstreamInfo, ColorInfo, DvProfile, Enhancement, Hdr10Info, HdrFormat, HdrMetadataFile,
        Mp4Facts, RpuInfo, Track,
    };
    use remuxkit_core::span::Role;
    use remuxkit_core::spec::{Extraction, TrackTransform, VideoEncoder};
    use remuxkit_core::testing::{
        as_av1_track, brighter_fel, dolby_vision_7, green_mile_in_av1, green_mile_in_ivf, hdr10,
        info, matroska_info, mp4_bake_facts_behind_an_empty_edit, mp4_carry_facts, mp4_cut_facts,
        mp4_pass_facts, wide_pq_dolby_vision, x265_encode,
    };

    /// The Dolby Vision and HDR10+ sections of an MP4 video beside its
    /// encode show where the mux feeds the video to the encode. The video's
    /// edit list cuts its start, which the carry refuses only to ffmpeg's
    /// own read of the file, as validate answers. Where the job is kept from
    /// the muxer, the carry stays refused, and the pane leaves the sections
    /// out
    #[test]
    fn the_metadata_sections_show_beside_an_encode_the_mux_feeds() {
        for numbered in [true, false] {
            let p81 = DvProfile::P8 { compat_id: 1 };
            let mut video = wide_pq_dolby_vision(0, p81, 8, None);
            if let Track::Video(video) = &mut video {
                video.common.mp4 = Some(mp4_cut_facts());
                video.common.number = numbered.then_some(1);
                video.bitstream = Some(BitstreamInfo {
                    dv_rpu: true,
                    hdr10plus: true,
                    hdr10plus_version: Some(1),
                    ..BitstreamInfo::default()
                });
            }
            let mut probe = info(vec![video]);
            probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
            let context = PlanContext {
                sources: vec![probe],
                ..PlanContext::default()
            };
            let probe = &context.sources[0];
            let mut spec = RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv");
            let encode = Some(x265_encode());
            spec.transforms = vec![TrackTransform {
                track: track(),
                intents: Intents::Video(VideoIntents {
                    encode,
                    ..VideoIntents::default()
                }),
            }];

            let pane = Pane::new(Scope::Track(track()));
            let gpus = std::collections::BTreeMap::new();
            let (detections, focus) = (HashMap::new(), Focus::default());
            let saved_sets = SavedSets::default();
            let inputs = SectionInputs {
                pane: &pane,
                spec: &spec,
                kept_in_webm: &[],
                tracks: &[track()],
                sources: &context.sources,
                context: &context,
                files: &context.files,
                crop_detections: &detections,
                encode_on: EncodeOnFacts {
                    devices: None,
                    encode_gpus: &gpus,
                    starts_on: VideoEncoder::Cpu,
                },
                line: None,
                line_trial: None,
                saved_sets: &saved_sets,
                focus: &focus,
            };
            let metadata = |offer: &Offer| {
                matches!(offer, Offer::DolbyVision { .. } | Offer::Hdr10Plus { .. })
            };
            let sections = offers(track(), probe).into_iter().filter(metadata);
            let shown: Vec<bool> = sections
                .map(|offer| widget(inputs, offer).is_some())
                .collect();
            assert_eq!(shown, [numbered, numbered], "{numbered}");
        }
    }

    /// A Matroska file holding the profile 7 FEL track
    fn probe() -> MediaInfo {
        let mut probe = info(vec![dolby_vision_7(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        probe
    }

    fn track() -> TrackRef {
        TrackRef::input(0)
    }

    /// The video set `edit` leaves behind on the profile 7 track, starting
    /// from `current`. No file has been picked
    fn apply(current: Option<VideoIntents>, edit: VideoEdit) -> VideoIntents {
        apply_to(&probe(), &HdrMetadataFiles::new(), current, edit)
    }

    /// The video set `edit` leaves behind on track 0 of `probe`, starting
    /// from `current`. `files` holds what each picked file was read to hold.
    /// The output is a Matroska file
    fn apply_to(
        probe: &MediaInfo,
        files: &HdrMetadataFiles,
        current: Option<VideoIntents>,
        edit: VideoEdit,
    ) -> VideoIntents {
        let current = current.map(Intents::Video);
        match edited(
            current.as_ref(),
            track(),
            &|_| Some(Cow::Borrowed(probe)),
            files,
            edit,
            &EncodeOnPick::CPU,
            false,
        ) {
            Intents::Video(video) => video,
            other => panic!("a video track keeps its kind: {other:?}"),
        }
    }

    /// The Dolby Vision set `edits` leave behind on the profile 7 track,
    /// after the switch turns it on. No file has been picked
    fn dolby_vision(edits: &[VideoEdit]) -> DolbyVision {
        switched_on(&probe(), &HdrMetadataFiles::new(), edits)
    }

    /// The Dolby Vision set `edits` leave behind on track 0 of `probe`,
    /// after the switch turns it on. `files` holds what each picked file
    /// was read to hold
    fn switched_on(
        probe: &MediaInfo,
        files: &HdrMetadataFiles,
        edits: &[VideoEdit],
    ) -> DolbyVision {
        let on = [VideoEdit::DolbyVision(true)];
        let video = applied(probe, files, &[&on[..], edits].concat());

        video.dolby_vision.expect("the section is on")
    }

    /// The video set `edits` leave behind on track 0 of `probe`, each
    /// applied in turn from no set. `files` holds what each picked file was
    /// read to hold
    fn applied(probe: &MediaInfo, files: &HdrMetadataFiles, edits: &[VideoEdit]) -> VideoIntents {
        let mut video = None;
        for edit in edits {
            video = Some(apply_to(probe, files, video, edit.clone()));
        }

        video.unwrap_or_default()
    }

    /// The FEL use of the encode `video` holds
    fn fel_use(video: &VideoIntents) -> Option<FelUse> {
        video.encode.as_ref().and_then(|encode| encode.fel)
    }

    /// The source and the target of the set `video` holds
    fn source_and_target(video: &VideoIntents) -> Option<(RpuSource, DvTarget)> {
        let dv = video.dolby_vision.as_ref()?;

        Some((dv.source.clone(), dv.target))
    }

    /// The Dolby Vision section's facts on track 0 of `probe` with `video`
    /// set. No file has been picked. The output is a Matroska file
    fn section_facts(probe: &MediaInfo, video: &VideoIntents) -> dolby_vision::Facts {
        let probed = probe.video(0).expect("track 0 is the video track");
        let none = HdrMetadataFiles::new();
        let (container, no_sources) = (&probe.container, Vec::new());
        let matroska = WrittenInto::Matroska;

        dolby_vision_facts(
            probed,
            container,
            Some(video),
            &none,
            matroska,
            false,
            no_sources,
        )
    }

    /// The names of the profile picker's choices on track 0 of `probe`
    /// with `video` set
    fn target_names(probe: &MediaInfo, video: &VideoIntents) -> Vec<String> {
        let choices = section_facts(probe, video).targets;

        choices.iter().map(ToString::to_string).collect()
    }

    /// The Dolby Vision header's line on track 0 of `probe` with `video`
    /// set
    fn dolby_vision_summary(probe: &MediaInfo, video: &VideoIntents) -> String {
        dolby_vision::summary(&section_facts(probe, video))
    }

    /// The profiles of the Dolby Vision line that CHANGES prints for track
    /// 0 of `probe` with `video` set, such as `P8.1 → P10.1`. `None` without
    /// that line. No file has been picked. The output is a Matroska file
    fn changes_dolby_vision(probe: &MediaInfo, video: &VideoIntents) -> Option<String> {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: track(),
            intents: Intents::Video(video.clone()),
        });
        let context = PlanContext {
            sources: vec![probe.clone()],
            ..PlanContext::default()
        };
        let lines = changes(&spec, &context);
        let line = lines.into_iter().find(|line| {
            matches!(
                line,
                Change::Transform {
                    change: TransformChange::DolbyVision { .. },
                    ..
                }
            )
        })?;
        let spans = line.spans().into_iter();
        let profiles = spans.filter(|span| span.role == Role::DolbyVision);

        Some(profiles.map(|span| span.text).collect())
    }

    /// The edits that switch the Dolby Vision section on and encode the
    /// track to AV1
    fn section_on_into_av1() -> [VideoEdit; 3] {
        [
            VideoEdit::DolbyVision(true),
            VideoEdit::Encode(true),
            VideoEdit::Codec(VideoCodec::Av1, None),
        ]
    }

    /// The HDR10+ header's word on track 0 of `probe` with `video` set
    fn hdr10plus_summary(probe: &MediaInfo, video: &VideoIntents) -> &'static str {
        let probed = probe.video(0).expect("track 0 is the video track");
        let offer = (offers(track(), probe).into_iter()).find_map(|offer| match offer {
            Offer::Hdr10Plus {
                present,
                measurable,
            } => Some((present, measurable)),
            _ => None,
        });
        let (present, measurable) = offer.expect("the track is offered HDR10+");
        let facts = hdr10plus::Facts {
            present,
            measurable,
            carried: carries_hdr10plus(probed, Some(video), &probe.container),
        };

        hdr10plus::summary(video.hdr10plus.as_ref(), facts)
    }

    /// A Matroska file holding a Dolby Vision track of `profile` with
    /// BT.2020 primaries and PQ. Its RPUs are of `rpu_profile`, with the
    /// enhancement layer `layer`
    fn wide_pq_probe(profile: DvProfile, rpu_profile: u8, layer: Option<Enhancement>) -> MediaInfo {
        matroska_info(vec![wide_pq_dolby_vision(0, profile, rpu_profile, layer)])
    }

    /// A Matroska file holding a P8.4 track: profile 8 RPUs on an HLG picture
    fn hlg_p8_4_probe() -> MediaInfo {
        let mut probe = wide_pq_probe(DvProfile::P8 { compat_id: 4 }, 8, None);
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        video.color.transfer = Some("arib-std-b67".to_owned());

        probe
    }

    /// A Matroska file holding a profile 5 track whose picture declares no
    /// colour, as profile 5 pictures do
    fn profile_5_probe() -> MediaInfo {
        let mut probe = wide_pq_probe(DvProfile::P5, 5, None);
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        video.color = ColorInfo::default();
        probe
    }

    /// A Matroska file holding a PQ track without Dolby Vision. Its frames
    /// carry HDR10+ when `hdr10plus` is set
    fn hdr10_probe(hdr10plus: bool) -> MediaInfo {
        let mut probe = info(vec![hdr10(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        video.bitstream = Some(BitstreamInfo {
            hdr10plus,
            hdr10: Some(Hdr10Info {
                max_cll: Some(900),
                max_fall: Some(300),
                min_luminance: Some(0.005),
                max_luminance: Some(1000.0),
                mastering_primaries: None,
            }),
            ..BitstreamInfo::default()
        });
        probe
    }

    /// `hdr10_probe` with a picture that can be measured: 10-bit 4:2:0
    /// with the BT.2020 matrix
    fn measurable_probe(hdr10plus: bool) -> MediaInfo {
        let mut probe = hdr10_probe(hdr10plus);
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        measurable(video);
        probe
    }

    /// Makes `video` a picture that can be measured for HDR10+: 10-bit
    /// 4:2:0 with the BT.2020 matrix
    fn measurable(video: &mut VideoTrack) {
        video.pix_fmt = Some("yuv420p10le".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
    }

    #[test]
    fn a_measurable_track_without_hdr10plus_starts_at_a_measurement() {
        let none = HdrMetadataFiles::new();
        let switched = |probe: &MediaInfo| {
            let video = apply_to(probe, &none, None, VideoEdit::Hdr10Plus(true));
            let dolby_vision = switched_on(probe, &none, &[]);
            (video.hdr10plus, dolby_vision.source)
        };

        assert_eq!(
            switched(&measurable_probe(false)),
            (
                Some(Hdr10Plus::Measured),
                RpuSource::MeasuredHdr10Plus {
                    peak: PeakSource::BrightestBlock
                }
            )
        );
        // the frames' own HDR10+ comes first
        assert_eq!(
            switched(&measurable_probe(true)),
            (
                Some(Hdr10Plus::Drop),
                RpuSource::Hdr10Plus {
                    peak: PeakSource::Histogram,
                    file: None
                }
            )
        );

        // an AV1 track is measured as an HEVC track is
        let mut av1 = measurable_probe(false);
        let Track::Video(video) = &mut av1.tracks[0] else {
            unreachable!()
        };
        as_av1_track(video);
        assert_eq!(switched(&av1), switched(&measurable_probe(false)), "AV1");

        // so is a track of an MP4 file that remuxkit's MP4 reader serves
        let mut mp4 = measurable_probe(false);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let Track::Video(video) = &mut mp4.tracks[0] else {
            unreachable!()
        };
        video.common.mp4 = Some(mp4_pass_facts());
        assert_eq!(switched(&mp4), switched(&measurable_probe(false)), "MP4");
    }

    #[test]
    fn a_measurement_starts_at_brightest_block_and_keeps_its_own_peak() {
        let none = HdrMetadataFiles::new();
        let probe = measurable_probe(true);
        let source = |edits: &[VideoEdit]| switched_on(&probe, &none, edits).source;
        let measured = VideoEdit::RpuSource(RpuSourceChoice::GeneratedMeasured);
        let histogram99 = VideoEdit::Peak(PeakSource::Histogram99);

        assert_eq!(
            source(std::slice::from_ref(&measured)),
            RpuSource::MeasuredHdr10Plus {
                peak: PeakSource::BrightestBlock
            }
        );
        assert_eq!(
            source(&[measured.clone(), histogram99.clone(), measured.clone()]),
            RpuSource::MeasuredHdr10Plus {
                peak: PeakSource::Histogram99
            }
        );
        // the track's HDR10+ starts at its own default
        assert_eq!(
            source(&[measured, VideoEdit::RpuSource(RpuSourceChoice::Generated)]),
            RpuSource::Hdr10Plus {
                peak: PeakSource::Histogram,
                file: None
            }
        );
        // a JSON keeps the peak of the track's HDR10+
        let json = PathBuf::from("in.json");
        let picked_json = VideoEdit::FilePicked(HdrFilePurpose::Generate, json.clone());
        assert_eq!(
            source(&[histogram99, picked_json]),
            RpuSource::Hdr10Plus {
                peak: PeakSource::Histogram99,
                file: Some(json)
            }
        );
    }

    #[test]
    fn a_track_without_dolby_vision_starts_at_its_own_hdr10plus() {
        let none = HdrMetadataFiles::new();
        let generated = switched_on(&hdr10_probe(true), &none, &[]);
        assert_eq!(
            (generated.source, generated.target),
            (
                RpuSource::Hdr10Plus {
                    peak: PeakSource::Histogram,
                    file: None
                },
                DvTarget::Keep
            )
        );
        let edits = [VideoEdit::Peak(PeakSource::MaxScl), VideoEdit::Level6(true)];
        let edited = switched_on(&hdr10_probe(true), &none, &edits);
        assert_eq!(
            edited.source,
            RpuSource::Hdr10Plus {
                peak: PeakSource::MaxScl,
                file: None
            }
        );
        assert_eq!(
            edited.level6,
            Some(Level6 {
                max_display_mastering_luminance: 1000,
                min_display_mastering_luminance: 50,
                max_content_light_level: 900,
                max_frame_average_light_level: 300,
            }),
            "an L6 edit starts at the track's HDR10 metadata"
        );

        // without the mastering display's range, the light levels still carry over
        let mut unmastered = hdr10_probe(true);
        let Track::Video(video) = &mut unmastered.tracks[0] else {
            unreachable!()
        };
        if let Some(bitstream) = video.bitstream.as_mut() {
            bitstream.hdr10 = Some(Hdr10Info {
                max_cll: Some(900),
                max_fall: Some(300),
                min_luminance: None,
                max_luminance: None,
                mastering_primaries: None,
            });
        }
        let edited = switched_on(&unmastered, &none, &[VideoEdit::Level6(true)]);
        assert_eq!(
            edited.level6,
            Some(Level6 {
                max_display_mastering_luminance: 0,
                min_display_mastering_luminance: 0,
                max_content_light_level: 900,
                max_frame_average_light_level: 300,
            })
        );

        // with neither and a picture that cannot be measured, no source is
        // chosen until a file is picked
        let unchosen = switched_on(&hdr10_probe(false), &none, &[]);
        assert_eq!(unchosen.source, RpuSource::Track);
    }

    #[test]
    fn a_picked_file_brings_its_targets_and_values() {
        let path = PathBuf::from("other.rpu.bin");
        let level6 = Level6 {
            max_display_mastering_luminance: 1000,
            min_display_mastering_luminance: 1,
            max_content_light_level: 0,
            max_frame_average_light_level: 0,
        };
        let read = |profile, level6| {
            let first = RpuInfo {
                profile,
                enhancement: None,
                dm_version: 2,
                active_area: None,
                level6,
                mapped: false,
                el_units: false,
                rpus_in_access_unit: 1,
            };
            let file = Ok(HdrMetadataFile::Rpu { count: 10, first });
            HdrMetadataFiles::from([(path.clone(), file)])
        };
        let file = VideoEdit::FilePicked(HdrFilePurpose::Rpu, path.clone());
        // the track's profile 7 has a PQ picture, which 8.1 is written onto
        let mut pq = probe();
        let Track::Video(video) = &mut pq.tracks[0] else {
            unreachable!()
        };
        video.color.transfer = Some("smpte2084".to_owned());

        // the track's profile 7 is at 8.1, which a profile 8 file cannot
        // convert to, so the target moves to keep
        let p8 = read(8, Some(level6));
        let taken = switched_on(&pq, &p8, &[file.clone(), VideoEdit::Level6(true)]);
        assert_eq!(
            (&taken.source, taken.target),
            (&RpuSource::File(path.clone()), DvTarget::Keep)
        );
        assert_eq!(
            taken.level6,
            Some(level6),
            "an L6 edit starts at the file's values"
        );
        // a file is picked before it is read, and the target waits for
        // the read of that file
        let none = HdrMetadataFiles::new();
        let picked = switched_on(&pq, &none, std::slice::from_ref(&file));
        assert_eq!(picked.target, DvTarget::Profile81);
        let video = VideoIntents {
            dolby_vision: Some(picked),
            hdr10plus: None,
            encode: None,
        };
        let target = |edit| {
            let video = apply_to(&pq, &p8, Some(video.clone()), edit);
            video.dolby_vision.map(|dv| dv.target)
        };
        assert_eq!(
            target(VideoEdit::FileRead("another.rpu.bin".into())),
            Some(DvTarget::Profile81)
        );
        assert_eq!(
            target(VideoEdit::FileRead(path.clone())),
            Some(DvTarget::Keep)
        );
        // a profile 7 file converts to 8.1 as well
        let p7 = read(7, None);
        assert_eq!(
            switched_on(&pq, &p7, std::slice::from_ref(&file)).target,
            DvTarget::Profile81
        );

        // back on the track's own RPUs, which keep allows as well
        let own = switched_on(
            &pq,
            &p8,
            &[file.clone(), VideoEdit::RpuSource(RpuSourceChoice::Track)],
        );
        assert_eq!((own.source, own.target), (RpuSource::Track, DvTarget::Keep));

        // on HLG a file without a mapping is converted to 8.4
        let mut hlg = pq.clone();
        let Track::Video(video) = &mut hlg.tracks[0] else {
            unreachable!()
        };
        video.color.transfer = Some("arib-std-b67".to_owned());
        let converted = switched_on(&hlg, &p8, std::slice::from_ref(&file));
        assert_eq!(converted.target, DvTarget::Profile84);
    }

    #[test]
    fn the_switch_starts_at_the_first_target_the_track_offers() {
        let on = dolby_vision(&[]);
        assert_eq!(on.target, DvTarget::Profile81);
        assert!(!on.has_edit(), "the edits start empty");

        let off = apply(
            Some(apply(None, VideoEdit::DolbyVision(true))),
            VideoEdit::DolbyVision(false),
        );
        assert_eq!(off.dolby_vision, None);
        assert!(
            Intents::Video(off).is_empty(),
            "an empty set takes the entry out"
        );
    }

    /// An MP4 file holding the profile 7 FEL track, of which remuxkit's MP4
    /// reader says `facts`
    fn mp4_probe(facts: Mp4Facts) -> MediaInfo {
        mp4_probe_of(dolby_vision_7(0), facts)
    }

    /// An MP4 file holding `video` under the track_ID 1, of which
    /// remuxkit's MP4 reader says `facts`
    fn mp4_probe_of(video: Track, facts: Mp4Facts) -> MediaInfo {
        let mut probe = info(vec![video]);
        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        video.common.number = Some(1);
        video.common.mp4 = Some(facts);
        probe
    }

    /// An encode of an MP4 track that the reader does not serve for the
    /// carry keeps its Dolby Vision and HDR10+ from changing. The encode
    /// drops the sets, as the pane leaves the sections out beside it. A
    /// track the reader serves for the carry keeps them across its encode
    #[test]
    fn an_encode_of_an_mp4_track_drops_its_dolby_vision_and_hdr10plus_sets() {
        let none = HdrMetadataFiles::new();
        let probe = mp4_probe(mp4_pass_facts());
        let probed = probe.video(0).unwrap();
        let set = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            ..apply_to(&probe, &none, None, VideoEdit::DolbyVision(true))
        };
        assert!(set.dolby_vision.is_some());
        assert!(encode_allows_metadata_changes(
            probed,
            Some(&set),
            &probe.container
        ));

        let encoded = apply_to(&probe, &none, Some(set.clone()), VideoEdit::Encode(true));
        assert!(encoded.encode.is_some());
        assert_eq!(encoded.dolby_vision, None);
        assert_eq!(encoded.hdr10plus, None);
        let encoded = Some(&encoded);
        assert!(!encode_allows_metadata_changes(
            probed,
            encoded,
            &probe.container
        ));

        // the encode drops the layer, so the target becomes one without it
        let carried = mp4_probe(mp4_carry_facts());
        let encoded = apply_to(&carried, &none, Some(set), VideoEdit::Encode(true));
        let target = encoded.dolby_vision.as_ref().map(|dv| dv.target);
        assert_eq!(target, Some(DvTarget::Profile81));
        assert_eq!(encoded.hdr10plus, Some(Hdr10Plus::Drop));
        let probed = carried.video(0).unwrap();
        assert!(encode_allows_metadata_changes(
            probed,
            Some(&encoded),
            &carried.container
        ));
    }

    /// On an MP4 track that remuxkit's MP4 reader serves for the bake and
    /// not for the carry, the bake lets the Dolby Vision change, and the
    /// encode of the base layer does not. A bake turned off and on again
    /// takes the target a bake starts at
    #[test]
    fn a_bake_turned_on_again_on_an_mp4_track_the_carry_refuses_gets_its_target_back() {
        // a FEL that brightens the picture, which an encode bakes by
        // default
        let probe = mp4_probe_of(brighter_fel(0), mp4_bake_facts_behind_an_empty_edit());
        let none = HdrMetadataFiles::new();
        let apply = |current, edit| apply_to(&probe, &none, current, edit);
        let target = |video: &VideoIntents| video.dolby_vision.as_ref().map(|dv| dv.target);

        let baked = apply(None, VideoEdit::Encode(true));
        assert_eq!(
            (fel_use(&baked), target(&baked)),
            (None, Some(DvTarget::Profile81))
        );
        let base_layer = apply(Some(baked), VideoEdit::BakeFel(false));
        assert_eq!(target(&base_layer), None);
        let baked_again = apply(Some(base_layer), VideoEdit::BakeFel(true));
        assert_eq!(
            (fel_use(&baked_again), target(&baked_again)),
            (Some(FelUse::Composed), Some(DvTarget::Profile81))
        );

        let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: track(),
            intents: Intents::Video(baked_again),
        });
        let context = PlanContext {
            sources: vec![probe.clone()],
            files: none,
            ..PlanContext::default()
        };
        assert_eq!(spec.validate(&context), Ok(()));
    }

    #[test]
    fn a_track_with_no_conversion_to_offer_starts_at_keep() {
        let mut probe = probe();
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        let rpu = video.rpu.as_mut().unwrap();
        (rpu.profile, rpu.enhancement, rpu.mapped) = (8, None, false);

        let on = VideoEdit::DolbyVision(true);
        let files = HdrMetadataFiles::new();
        let set = apply_to(&probe, &files, None, on);
        assert_eq!(set.dolby_vision.unwrap().target, DvTarget::Keep);
    }

    #[test]
    fn none_takes_the_edits_with_it() {
        let edits = [
            VideoEdit::Area(Area::Crop),
            VideoEdit::CmVersion(true),
            VideoEdit::Level6(true),
        ];
        let kept = dolby_vision(&[&edits[..], &[VideoEdit::Target(DvTarget::Mel)]].concat());
        assert_eq!(kept.target, DvTarget::Mel);
        assert!(kept.has_edit(), "another target keeps them");

        let removed = dolby_vision(&[&edits[..], &[VideoEdit::Target(DvTarget::Removed)]].concat());
        assert_eq!(removed.target, DvTarget::Removed);
        assert!(!removed.has_edit());
    }

    #[test]
    fn an_edit_starts_from_the_values_the_track_has() {
        // the fixture's RPU: the offsets of its L5, the values of its L6
        let area = dolby_vision(&[VideoEdit::Area(Area::Offsets)]);
        assert_eq!(area.active_area.unwrap().offsets(), [0, 0, 280, 280]);
        let moved = dolby_vision(&[
            VideoEdit::Area(Area::Offsets),
            VideoEdit::Offset(Side::Top, 40),
        ]);
        assert_eq!(moved.active_area.unwrap().offsets(), [0, 0, 40, 280]);
        // a field typed before the picker was touched still starts there
        let typed = dolby_vision(&[VideoEdit::Offset(Side::Left, 8)]);
        assert_eq!(typed.active_area.unwrap().offsets(), [8, 0, 280, 280]);
        assert_eq!(
            dolby_vision(&[VideoEdit::Area(Area::Crop)]).active_area,
            Some(ActiveArea::Crop)
        );

        let l6 = dolby_vision(&[VideoEdit::Level6(true)]).level6.unwrap();
        assert_eq!(
            l6,
            Level6 {
                max_display_mastering_luminance: 4000,
                min_display_mastering_luminance: 50,
                max_content_light_level: 5183,
                max_frame_average_light_level: 1180,
            }
        );
        let cll = dolby_vision(&[
            VideoEdit::Level6(true),
            VideoEdit::Luminance(Luminance::Cll, 900),
        ]);
        assert_eq!(cll.level6.unwrap().max_content_light_level, 900);
        assert_eq!(dolby_vision(&[VideoEdit::Level6(false)]).level6, None);
    }

    #[test]
    fn each_switch_leaves_the_other_sections_field_alone() {
        let dv = apply(None, VideoEdit::DolbyVision(true));
        let both = apply(Some(dv.clone()), VideoEdit::Hdr10Plus(true));
        assert_eq!(both.dolby_vision, dv.dolby_vision);
        assert_eq!(both.hdr10plus, Some(Hdr10Plus::Drop));

        let plus = apply(Some(both), VideoEdit::DolbyVision(false));
        assert_eq!(
            (plus.dolby_vision, plus.hdr10plus),
            (None, Some(Hdr10Plus::Drop))
        );
    }

    #[test]
    fn a_section_that_is_off_takes_no_edit() {
        let off = apply(None, VideoEdit::Target(DvTarget::Mel));
        assert_eq!(off, VideoIntents::default(), "no set to edit");
    }

    #[test]
    fn an_encode_converts_the_profile_7_rpus_of_the_track() {
        let converted = Some((RpuSource::Track, DvTarget::Profile81));
        let encoded = apply(None, VideoEdit::Encode(true));
        assert_eq!(source_and_target(&encoded), converted);

        // a set that keeps the enhancement layer moves to 8.1 too
        let on = apply(None, VideoEdit::DolbyVision(true));
        let mel = apply(Some(on), VideoEdit::Target(DvTarget::Mel));
        let encoded_mel = apply(Some(mel), VideoEdit::Encode(true));
        assert_eq!(source_and_target(&encoded_mel), converted);
        let picked_mel = apply(Some(encoded_mel), VideoEdit::Target(DvTarget::Mel));
        assert_eq!(source_and_target(&picked_mel), converted);

        let removed = apply(Some(picked_mel), VideoEdit::Target(DvTarget::Removed));
        let encoded_again = apply(Some(removed), VideoEdit::Encode(true));
        assert_eq!(
            source_and_target(&encoded_again),
            Some((RpuSource::Track, DvTarget::Removed))
        );

        // generated RPUs name no enhancement layer, so their `Keep` stays
        let generated = VideoIntents {
            dolby_vision: Some(DolbyVision {
                source: RpuSource::Hdr10Plus {
                    peak: PeakSource::default(),
                    file: None,
                },
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        };
        let encoded_generated = apply(Some(generated.clone()), VideoEdit::Encode(true));
        assert_eq!(encoded_generated.dolby_vision, generated.dolby_vision);

        // turning the encode off leaves the set at 8.1
        let off = apply(Some(encoded), VideoEdit::Encode(false));
        assert_eq!(source_and_target(&off), converted);
    }

    #[test]
    fn the_dolby_vision_target_follows_the_bake_fel_switch() {
        // a FEL that brightens the picture, which an encode bakes by
        // default
        let probe = matroska_info(vec![brighter_fel(0)]);
        let none = HdrMetadataFiles::new();
        let apply = |current, edit| apply_to(&probe, &none, current, edit);
        let target = |video: &VideoIntents| video.dolby_vision.as_ref().map(|dv| dv.target);

        // the bake leaves one layer, so the RPUs are converted to 8.1
        let encoded = apply(None, VideoEdit::Encode(true));
        assert_eq!(
            (fel_use(&encoded), target(&encoded)),
            (None, Some(DvTarget::Profile81))
        );

        // the base layer alone may keep its mapping
        let base_layer = apply(Some(encoded), VideoEdit::BakeFel(false));
        assert_eq!(fel_use(&base_layer), Some(FelUse::BaseLayer));
        let mapped = apply(
            Some(base_layer),
            VideoEdit::Target(DvTarget::Profile81Mapped),
        );
        assert_eq!(target(&mapped), Some(DvTarget::Profile81Mapped));

        // a baked picture is already mapped
        let baked = apply(Some(mapped), VideoEdit::BakeFel(true));
        assert_eq!(
            (fel_use(&baked), target(&baked)),
            (Some(FelUse::Composed), Some(DvTarget::Profile81))
        );

        // an AV1 encode bakes as well. The track declares no BT.2020 colour,
        // so its 8.1 is recorded as 10.2
        let baked_av1 = apply(Some(baked), VideoEdit::Codec(VideoCodec::Av1, None));
        assert_eq!(target(&baked_av1), Some(DvTarget::Profile81));
        assert_eq!(target_names(&probe, &baked_av1), ["P10.2", "none"]);
    }

    #[test]
    fn the_hdr10plus_section_follows_a_bake_that_starts_or_stops() {
        // a FEL that brightens the picture. The picture can be measured. Its
        // frames carry HDR10+
        let mut probe = matroska_info(vec![brighter_fel(0)]);
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        measurable(video);
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            ..BitstreamInfo::default()
        });
        let none = HdrMetadataFiles::new();
        let apply = |current, edit| apply_to(&probe, &none, current, edit);

        let encoded = apply(None, VideoEdit::Encode(true));
        assert_eq!(encoded.hdr10plus, Some(Hdr10Plus::Measured));
        // an AV1 encode bakes and measures as well
        let av1 = apply(
            Some(encoded.clone()),
            VideoEdit::Codec(VideoCodec::Av1, None),
        );
        assert_eq!(av1.hdr10plus, Some(Hdr10Plus::Measured));

        // a bake that stops keeps the track's own HDR10+, in either codec
        let stopped = apply(Some(encoded.clone()), VideoEdit::BakeFel(false));
        assert_eq!(stopped.hdr10plus, None);
        let av1_base_layer = apply(Some(av1), VideoEdit::BakeFel(false));
        assert_eq!(av1_base_layer.hdr10plus, None);
        let unencoded = apply(Some(encoded.clone()), VideoEdit::Encode(false));
        assert_eq!(unencoded.hdr10plus, None);

        // a section set to drop the HDR10+ stays when a bake stops or starts.
        // The frames carry HDR10+, so the switch drops it
        let dropped = apply(Some(encoded.clone()), VideoEdit::Hdr10Plus(true));
        let dropped_base_layer = apply(Some(dropped), VideoEdit::BakeFel(false));
        assert_eq!(dropped_base_layer.hdr10plus, Some(Hdr10Plus::Drop));
        let dropped_baked = apply(Some(dropped_base_layer), VideoEdit::BakeFel(true));
        assert_eq!(dropped_baked.hdr10plus, Some(Hdr10Plus::Drop));

        // with the HDR10+ switch off, the track keeps its own HDR10+ until a
        // bake starts
        let kept = apply(Some(encoded), VideoEdit::Hdr10Plus(false));
        let repicked = apply(Some(kept.clone()), VideoEdit::Codec(VideoCodec::Hevc, None));
        let starts_no_bake = "a pick of the codec that is set starts no bake";
        assert_eq!(repicked.hdr10plus, None, "{starts_no_bake}");
        let base_layer = apply(Some(kept), VideoEdit::BakeFel(false));
        assert_eq!(base_layer.hdr10plus, None);
        let baked = apply(Some(base_layer), VideoEdit::BakeFel(true));
        assert_eq!(baked.hdr10plus, Some(Hdr10Plus::Measured));
    }

    #[test]
    fn a_change_of_codec_keeps_the_choice_of_what_a_fel_encode_starts_from() {
        // a FEL that brightens the picture, which an encode bakes by
        // default
        let probe = matroska_info(vec![brighter_fel(0)]);
        let none = HdrMetadataFiles::new();
        let apply = |current, edit| apply_to(&probe, &none, current, edit);

        let encoded = apply(None, VideoEdit::Encode(true));
        let base_layer = apply(Some(encoded), VideoEdit::BakeFel(false));
        let av1 = apply(Some(base_layer), VideoEdit::Codec(VideoCodec::Av1, None));
        assert_eq!(fel_use(&av1), Some(FelUse::BaseLayer));
        let hevc = apply(Some(av1), VideoEdit::Codec(VideoCodec::Hevc, None));
        assert_eq!(fel_use(&hevc), Some(FelUse::BaseLayer));

        // AV1 bakes too, so a bake that is switched on stays
        let baked = apply(Some(hevc), VideoEdit::BakeFel(true));
        let baked_then_av1 = apply(Some(baked), VideoEdit::Codec(VideoCodec::Av1, None));
        assert_eq!(fel_use(&baked_then_av1), Some(FelUse::Composed));
    }

    #[test]
    fn a_gpus_av1_bakes_a_fel_by_default_and_keeps_a_choice_of_what_it_starts_from() {
        // a FEL that brightens the picture, which an encode bakes by
        // default
        let probe = matroska_info(vec![brighter_fel(0)]);
        let none = HdrMetadataFiles::new();
        let apply = |current, edit| apply_to(&probe, &none, current, edit);
        let qsv = EncodeOnPick {
            encoder: VideoEncoder::Qsv,
            gpu: Some("GPU".to_owned()),
            codecs: vec![(VideoCodec::Hevc, 14), (VideoCodec::Av1, 17)],
        };

        // Quick Sync's AV1 keeps the default, which bakes
        let encoded = apply(None, VideoEdit::Encode(true));
        let on_qsv = apply(Some(encoded), VideoEdit::EncodeOn(qsv.clone(), None));
        let av1 = apply(Some(on_qsv), VideoEdit::Codec(VideoCodec::Av1, Some(17)));
        assert_eq!(fel_use(&av1), None);
        let target = av1.dolby_vision.as_ref().map(|dv| dv.target);
        assert_eq!(target, Some(DvTarget::Profile81), "a bake writes 8.1");

        // a choice of either stays across a move onto Quick Sync's AV1
        for chosen in [true, false] {
            let picked = apply(None, VideoEdit::Encode(true));
            let picked = apply(Some(picked), VideoEdit::BakeFel(chosen));
            let on_qsv = apply(Some(picked), VideoEdit::EncodeOn(qsv.clone(), None));
            let av1 = apply(Some(on_qsv), VideoEdit::Codec(VideoCodec::Av1, Some(17)));
            let expected = if chosen {
                FelUse::Composed
            } else {
                FelUse::BaseLayer
            };
            assert_eq!(fel_use(&av1), Some(expected), "{chosen}");
        }
    }

    #[test]
    fn the_targets_leave_out_what_the_encode_rules_out() {
        let (probe, none) = (probe(), HdrMetadataFiles::new());
        let probed = probe.video(0).expect("track 0 is the video track");
        let offered_into = |video: &VideoIntents, into_webm| {
            let own = RpuSource::Track;
            offered_targets(
                probed,
                Some(video),
                &own,
                &probe.container,
                &none,
                into_webm,
            )
        };
        let offered = |video: &VideoIntents| offered_into(video, false);
        let keeps_layer = [DvTarget::Mel, DvTarget::Keep];

        let plain = offered(&VideoIntents::default());
        assert!(keeps_layer.iter().all(|target| plain.contains(target)));
        let encoded = apply(None, VideoEdit::Encode(true));
        let encoded_targets = offered(&encoded);
        assert!(
            !keeps_layer
                .iter()
                .any(|target| encoded_targets.contains(target))
        );
        assert!(encoded_targets.contains(&DvTarget::Profile81));

        // the RPUs go into AV1 as they go into HEVC, and lose the layer. A
        // WebM output takes no RPUs into AV1, and offers the removal alone
        let av1 = apply(Some(encoded), VideoEdit::Codec(VideoCodec::Av1, None));
        assert_eq!(offered(&av1), encoded_targets);
        assert_eq!(offered_into(&av1, true), [DvTarget::Removed]);
    }

    #[test]
    fn a_webm_output_offers_an_av1_track_the_removal_of_its_dolby_vision_alone() {
        let probe = green_mile_in_av1();
        let probed = probe.video(0).expect("track 0 is the video");
        let none = HdrMetadataFiles::new();
        let kept = VideoIntents::default();
        let own = RpuSource::Track;
        let offered = |into_webm| {
            offered_targets(
                probed,
                Some(&kept),
                &own,
                &probe.container,
                &none,
                into_webm,
            )
        };
        assert_eq!(offered(true), [DvTarget::Removed]);
        assert!(offered(false).contains(&DvTarget::Keep));

        // no source of RPUs, where Matroska offers several
        let offer = (offers(track(), &probe).into_iter())
            .find(|offer| matches!(offer, Offer::DolbyVision { .. }))
            .expect("the track is offered Dolby Vision");
        let hdr10plus = hdr10plus_present(track(), &probe);
        assert!(rpu_sources(&offer, hdr10plus, false).is_empty());
        assert!(!rpu_sources(&offer, hdr10plus, true).is_empty());

        // the switch starts at the removal, which validation runs
        let switched = |into_webm| {
            let on = VideoEdit::DolbyVision(true);
            let cpu = &EncodeOnPick::CPU;
            let reads = |_: &VideoIntents| Some(Cow::Borrowed(&probe));
            match edited(None, track(), &reads, &none, on, cpu, into_webm) {
                Intents::Video(video) => video,
                other => panic!("a video track keeps its kind: {other:?}"),
            }
        };
        let removed = DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        };
        let in_webm = switched(true);
        assert_eq!(in_webm.dolby_vision, Some(removed));
        assert_eq!(
            source_and_target(&switched(false)).map(|(_, t)| t),
            Some(DvTarget::Keep)
        );
        // the video alone, since WebM takes none of the other tracks
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.webm");
        spec.tracks.retain(|t| t.track_ref() == track());
        spec.transforms.push(TrackTransform {
            track: track(),
            intents: Intents::Video(in_webm),
        });
        let context = PlanContext {
            sources: vec![probe.clone()],
            files: none,
            ..PlanContext::default()
        };
        assert_eq!(spec.validate(&context), Ok(()));
    }

    #[test]
    fn the_dolby_vision_header_of_a_track_without_intents_is_its_line_of_changes() {
        // the AV1 `green-mile` alone in an IVF file gains a record in
        // Matroska
        let ivf = green_mile_in_ivf();
        let probed = ivf.video(0).expect("track 0 is the video");
        let none = HdrMetadataFiles::new();
        let matroska = WrittenInto::Matroska;
        let container = &ivf.container;
        let facts = dolby_vision_facts(probed, container, None, &none, matroska, false, Vec::new());
        let line = changes_dolby_vision(&ivf, &VideoIntents::default());
        assert_eq!(line.as_deref(), Some("P10 → P10.1"));
        assert_eq!(Some(dolby_vision::summary(&facts)), line);
    }

    #[test]
    fn picking_av1_keeps_the_dolby_vision_and_the_hdr10plus() {
        let encoded = apply(None, VideoEdit::Encode(true));
        let both = apply(Some(encoded), VideoEdit::Hdr10Plus(true));
        assert!(both.dolby_vision.is_some() && both.hdr10plus.is_some());

        // the pass writes both into AV1, as it does into HEVC
        let converted = Some((RpuSource::Track, DvTarget::Profile81));
        let av1 = apply(Some(both.clone()), VideoEdit::Codec(VideoCodec::Av1, None));
        assert_eq!(source_and_target(&av1), converted);
        assert_eq!(av1.hdr10plus, both.hdr10plus);
        let hevc = apply(Some(av1.clone()), VideoEdit::Codec(VideoCodec::Hevc, None));
        assert_eq!(source_and_target(&hevc), converted);

        // a GPU encoder without AV1 restarts the encode at HEVC, which keeps
        // the set
        let vulkan = EncodeOnPick {
            encoder: VideoEncoder::Vulkan,
            gpu: Some("GPU".to_owned()),
            codecs: vec![(VideoCodec::Hevc, 16)],
        };
        let on_gpu = apply(Some(av1), VideoEdit::EncodeOn(vulkan, None));
        assert_eq!(
            on_gpu.encode.as_ref().map(|encode| encode.codec),
            Some(VideoCodec::Hevc)
        );
        assert_eq!(source_and_target(&on_gpu), converted);
    }

    #[test]
    fn the_target_choices_take_the_names_of_the_outputs_codec() {
        let fel = wide_pq_probe(DvProfile::P7, 7, Some(Enhancement::Fel));
        let none = HdrMetadataFiles::new();
        let apply = |current, edit| apply_to(&fel, &none, current, edit);

        let on = apply(None, VideoEdit::DolbyVision(true));
        assert_eq!(
            target_names(&fel, &on),
            ["P8.1", "P7 MEL", "P8.1 mapped", "none", "keep"]
        );

        // an encode drops the enhancement layer. AV1 takes profile 10's
        // names
        let hevc = apply(Some(on), VideoEdit::Encode(true));
        assert_eq!(target_names(&fel, &hevc), ["P8.1", "P8.1 mapped", "none"]);
        let av1 = apply(Some(hevc), VideoEdit::Codec(VideoCodec::Av1, None));
        assert_eq!(target_names(&fel, &av1), ["P10.1", "P10.1 mapped", "none"]);
    }

    #[test]
    fn keep_takes_the_name_of_the_profile_it_writes() {
        let none = HdrMetadataFiles::new();

        // a P8.1 track keeps its profile in HEVC and becomes P10.1 in AV1
        let p81 = wide_pq_probe(DvProfile::P8 { compat_id: 1 }, 8, None);
        let into_hevc = [VideoEdit::DolbyVision(true), VideoEdit::Encode(true)];
        let hevc = applied(&p81, &none, &into_hevc);
        assert_eq!(target_names(&p81, &hevc), ["none", "keep"]);
        let av1 = apply_to(
            &p81,
            &none,
            Some(hevc),
            VideoEdit::Codec(VideoCodec::Av1, None),
        );
        assert_eq!(target_names(&p81, &av1), ["none", "P10.1"]);

        // a P5 track's RPUs keep their profile, which AV1 records as 10.0.
        // Their mapping is the IPT reshaping, which every P5 track has, so
        // the name leaves it out
        let p5 = wide_pq_probe(DvProfile::P5, 5, None);
        assert!(p5.video(0).unwrap().rpu.unwrap().mapped);
        let av1 = applied(&p5, &none, &section_on_into_av1());
        assert_eq!(target_names(&p5, &av1), ["none", "P10.0"]);

        // a P8.4 track's keep stays `keep` beside the conversion to P10.4.
        // Its mapping is the HLG curve, which every P8.4 track has
        let p84 = hlg_p8_4_probe();
        assert!(p84.video(0).unwrap().rpu.unwrap().mapped);
        let av1 = applied(&p84, &none, &section_on_into_av1());
        assert_eq!(target_names(&p84, &av1), ["P10.4", "none", "keep"]);

        // a mapped P8.1 track's keep keeps the mapping. It stays `keep` beside
        // the conversion to P10.1 mapped, and no pill reads P10.1
        let mut mapped = wide_pq_probe(DvProfile::P8 { compat_id: 1 }, 8, None);
        let Track::Video(video) = &mut mapped.tracks[0] else {
            unreachable!()
        };
        video.rpu.as_mut().unwrap().mapped = true;
        let av1 = applied(&mapped, &none, &section_on_into_av1());
        assert_eq!(
            target_names(&mapped, &av1),
            ["P10.1 mapped", "none", "keep"]
        );
    }

    #[test]
    fn an_hlg_track_starts_at_8_4_and_is_offered_no_8_1_mapped() {
        let none = HdrMetadataFiles::new();
        let on = [VideoEdit::DolbyVision(true)];
        let into_hevc = [VideoEdit::DolbyVision(true), VideoEdit::Encode(true)];
        let starts_at_8_4 = Some((RpuSource::Track, DvTarget::Profile84));

        // the record over an HLG picture says 8.4, so 8.1 mapped would fail
        // verify
        let p84 = hlg_p8_4_probe();
        let kept = applied(&p84, &none, &on);
        assert_eq!(source_and_target(&kept), starts_at_8_4);
        assert_eq!(target_names(&p84, &kept), ["P8.4", "none", "keep"]);
        let hevc = applied(&p84, &none, &into_hevc);
        assert_eq!(source_and_target(&hevc), starts_at_8_4);

        // a P10.4 AV1 track, kept and encoded to HEVC
        let mut p104 = hlg_p8_4_probe();
        let Track::Video(video) = &mut p104.tracks[0] else {
            unreachable!()
        };
        as_av1_track(video);
        video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 4 });
        let kept = applied(&p104, &none, &on);
        assert_eq!(source_and_target(&kept), starts_at_8_4);
        assert_eq!(target_names(&p104, &kept), ["P10.4", "none", "keep"]);
        let hevc = applied(&p104, &none, &into_hevc);
        assert_eq!(source_and_target(&hevc), starts_at_8_4);
        assert_eq!(target_names(&p104, &hevc), ["P8.4", "none", "keep"]);
    }

    #[test]
    fn an_av1_track_of_matroska_is_converted_under_the_names_of_av1() {
        let none = HdrMetadataFiles::new();
        let mut p10 = wide_pq_probe(DvProfile::P10 { compat_id: 1 }, 8, None);
        let Track::Video(video) = &mut p10.tracks[0] else {
            unreachable!()
        };
        as_av1_track(video);
        video.rpu.as_mut().unwrap().mapped = true;

        // the track stays AV1, and its RPUs keep their profile and mapping
        let on = applied(&p10, &none, &[VideoEdit::DolbyVision(true)]);
        assert_eq!(target_names(&p10, &on), ["P10.1 mapped", "none", "keep"]);
        let removed = apply_to(&p10, &none, Some(on), VideoEdit::Target(DvTarget::Removed));
        assert_eq!(dolby_vision_summary(&p10, &removed), "P10.1 → none");
    }

    #[test]
    fn an_encode_of_an_av1_track_carries_its_metadata_under_the_names_of_the_output() {
        let none = HdrMetadataFiles::new();
        let mut p10 = wide_pq_probe(DvProfile::P10 { compat_id: 1 }, 8, None);
        let Track::Video(video) = &mut p10.tracks[0] else {
            unreachable!()
        };
        as_av1_track(video);
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            hdr10plus_version: Some(1),
            ..BitstreamInfo::default()
        });

        // into HEVC, the kept RPUs say P8.1
        let section_on_into_hevc = [
            VideoEdit::DolbyVision(true),
            VideoEdit::Encode(true),
            VideoEdit::Codec(VideoCodec::Hevc, None),
        ];
        let into_hevc = applied(&p10, &none, &section_on_into_hevc);
        assert_eq!(target_names(&p10, &into_hevc), ["none", "P8.1"]);
        assert_eq!(dolby_vision_summary(&p10, &into_hevc), "P10.1 → P8.1");
        assert_eq!(hdr10plus_summary(&p10, &into_hevc), "kept");
        // into AV1, they stay P10.1
        let into_av1 = applied(&p10, &none, &section_on_into_av1());
        assert_eq!(target_names(&p10, &into_av1), ["none", "keep"]);
        assert_eq!(hdr10plus_summary(&p10, &into_av1), "kept");
    }

    /// The RPU sources the Dolby Vision offer of track 0 of `probe` gives
    /// the section, and the offer's targets
    fn offered_sources(probe: &MediaInfo) -> (Vec<RpuSourceChoice>, Vec<DvTarget>) {
        let offer = offers(track(), probe)
            .into_iter()
            .find(|offer| matches!(offer, Offer::DolbyVision { .. }))
            .expect("a Dolby Vision offer");
        let sources = rpu_sources(&offer, hdr10plus_present(track(), probe), true);
        let Offer::DolbyVision { targets, .. } = offer else {
            unreachable!("the offer found is of Dolby Vision");
        };

        (sources, targets)
    }

    #[test]
    fn a_p5_or_p10_0_track_keeps_its_own_rpus_in_every_stream() {
        let none = HdrMetadataFiles::new();
        let on = [VideoEdit::DolbyVision(true)];

        // a P5 track starts at keep, and is offered no conversion. AV1
        // records its RPUs as 10.0
        let p5 = profile_5_probe();
        let kept = applied(&p5, &none, &on);
        assert_eq!(
            source_and_target(&kept),
            Some((RpuSource::Track, DvTarget::Keep))
        );
        assert_eq!(target_names(&p5, &kept), ["none", "keep"]);
        let into_av1 = applied(&p5, &none, &section_on_into_av1());
        assert_eq!(target_names(&p5, &into_av1), ["none", "P10.0"]);
        assert_eq!(dolby_vision_summary(&p5, &into_av1), "P5 → P10.0");

        // a P10.0 AV1 track comes out of HEVC as P5
        let mut p10_0 = wide_pq_probe(DvProfile::P10 { compat_id: 0 }, 5, None);
        let Track::Video(video) = &mut p10_0.tracks[0] else {
            unreachable!()
        };
        as_av1_track(video);
        let kept = applied(&p10_0, &none, &on);
        assert_eq!(target_names(&p10_0, &kept), ["none", "keep"]);
        let section_on_into_hevc = [
            VideoEdit::DolbyVision(true),
            VideoEdit::Encode(true),
            VideoEdit::Codec(VideoCodec::Hevc, None),
        ];
        let into_hevc = applied(&p10_0, &none, &section_on_into_hevc);
        assert_eq!(target_names(&p10_0, &into_hevc), ["none", "P5"]);
        assert_eq!(dolby_vision_summary(&p10_0, &into_hevc), "P10.0 → P5");

        // no RPU file, no generation and no measurement brings RPUs of
        // profile 5. A PQ track without Dolby Vision is offered all three
        for probe in [&p5, &p10_0] {
            assert_eq!(offered_sources(probe).0, [RpuSourceChoice::Track]);
        }
        let hdr10 = measurable_probe(true);
        assert_eq!(
            offered_sources(&hdr10).0,
            [
                RpuSourceChoice::File,
                RpuSourceChoice::Generated,
                RpuSourceChoice::GeneratedFile,
                RpuSourceChoice::GeneratedMeasured,
            ]
        );
    }

    #[test]
    fn every_edit_the_gear_offers_on_an_ivf_files_av1_track_runs() {
        // the AV1 `green-mile` alone in an IVF file, which holds no record.
        // The probe read the sequence header of its first frame
        let mut ivf = green_mile_in_ivf();
        if let Track::Video(video) = &mut ivf.tracks[0] {
            video.coded = Some(Default::default());
        }
        let video = ivf.video(0).expect("track 0 is the video");
        let count = video.common.frames.expect("the fixture counts its frames");
        let first = video.rpu.expect("the fixture's first RPU");
        let (rpus, json) = (PathBuf::from("other.rpu.bin"), PathBuf::from("other.json"));
        let files = HdrMetadataFiles::from([
            (rpus.clone(), Ok(HdrMetadataFile::Rpu { count, first })),
            (
                json.clone(),
                Ok(HdrMetadataFile::Hdr10Plus {
                    count,
                    scenes_cover_frames: true,
                }),
            ),
        ]);

        // the gear shows both sections, and every source of RPUs
        let (sources, targets) = offered_sources(&ivf);
        assert_eq!(
            sources,
            [
                RpuSourceChoice::Track,
                RpuSourceChoice::File,
                RpuSourceChoice::Generated,
                RpuSourceChoice::GeneratedFile,
                RpuSourceChoice::GeneratedMeasured,
            ]
        );
        assert!(hdr10plus_present(track(), &ivf) && hdr10plus_measurable(track(), &ivf));

        // each target, with an edit so that keep changes something, and
        // each other source of RPUs or of HDR10+
        let dolby_vision = |edit| {
            let on = [VideoEdit::DolbyVision(true), VideoEdit::Area(Area::Crop)];
            [&on[..], &[edit]].concat()
        };
        let mut edits: Vec<Vec<VideoEdit>> = (targets.into_iter())
            .map(|target| dolby_vision(VideoEdit::Target(target)))
            .collect();
        edits.extend(
            [
                VideoEdit::RpuSource(RpuSourceChoice::Generated),
                VideoEdit::RpuSource(RpuSourceChoice::GeneratedMeasured),
                VideoEdit::FilePicked(HdrFilePurpose::Rpu, rpus),
                VideoEdit::FilePicked(HdrFilePurpose::Generate, json.clone()),
            ]
            .map(dolby_vision),
        );
        edits.extend([
            vec![VideoEdit::Hdr10Plus(true)],
            vec![VideoEdit::MeasureHdr10Plus],
            vec![VideoEdit::FilePicked(HdrFilePurpose::Hdr10Plus, json)],
        ]);

        // kept, which remuxkit's muxer reads, and also extracted as IVF
        let context = PlanContext {
            sources: vec![ivf.clone()],
            files: files.clone(),
            ..PlanContext::default()
        };
        for edits in edits {
            let video = applied(&ivf, &files, &edits);
            let mut spec = RemuxSpec::keeping_all(&ivf, "in.ivf", "out.mkv");
            spec.transforms.push(TrackTransform {
                track: track(),
                intents: Intents::Video(video),
            });
            assert_eq!(spec.validate(&context), Ok(()), "{edits:?}");
            spec.extracts.push(Extraction::track(track(), "in.0.ivf"));
            assert_eq!(spec.validate(&context), Ok(()), "{edits:?} extracted");
        }
    }

    #[test]
    fn the_dolby_vision_summary_is_the_line_changes_prints() {
        let none = HdrMetadataFiles::new();
        let set = |dolby_vision| VideoIntents {
            dolby_vision: Some(dolby_vision),
            ..VideoIntents::default()
        };
        let target = |target| {
            set(DolbyVision {
                target,
                ..DolbyVision::default()
            })
        };
        let reads_as_changes = |probe: &MediaInfo, video: &VideoIntents| {
            let line = changes_dolby_vision(probe, video);
            assert_eq!(Some(dolby_vision_summary(probe, video)), line, "{video:?}");
        };

        let fel = probe();
        for to in [DvTarget::Profile81, DvTarget::Mel, DvTarget::Removed] {
            reads_as_changes(&fel, &target(to));
        }
        // a P8.1 track kept in AV1, with the section on and off. Off, the
        // line is the one the encode implies
        let p81 = wide_pq_probe(DvProfile::P8 { compat_id: 1 }, 8, None);
        reads_as_changes(&p81, &applied(&p81, &none, &section_on_into_av1()));
        let into_av1 = [
            VideoEdit::Encode(true),
            VideoEdit::Codec(VideoCodec::Av1, None),
        ];
        let off = applied(&p81, &none, &into_av1);
        assert_eq!(off.dolby_vision, None);
        reads_as_changes(&p81, &off);
        // a P5 track kept in AV1
        let p5 = profile_5_probe();
        reads_as_changes(&p5, &applied(&p5, &none, &section_on_into_av1()));
        // RPUs generated for a track without Dolby Vision
        let hdr10 = hdr10_probe(true);
        let generated = set(DolbyVision {
            source: RpuSource::Hdr10Plus {
                peak: PeakSource::default(),
                file: None,
            },
            ..DolbyVision::default()
        });
        reads_as_changes(&hdr10, &generated);

        // without that line, the track reads as it is
        let unset = VideoIntents::default();
        for video in [unset.clone(), target(DvTarget::Keep)] {
            assert_eq!(changes_dolby_vision(&fel, &video), None);
            assert_eq!(dolby_vision_summary(&fel, &video), "P7 FEL");
        }
        assert_eq!(dolby_vision_summary(&hdr10, &unset), "none");
        // a file that was not read gives nothing to name
        let unread = set(DolbyVision {
            source: RpuSource::File("in.rpu.bin".into()),
            ..DolbyVision::default()
        });
        assert_eq!(changes_dolby_vision(&hdr10, &unread), None);
        assert_eq!(dolby_vision_summary(&hdr10, &unread), "none");
    }

    #[test]
    fn the_hdr10plus_header_reads_dropped_under_an_encode_that_loses_it() {
        let at_version = |version| {
            let mut probe = hdr10_probe(true);
            let Track::Video(video) = &mut probe.tracks[0] else {
                unreachable!()
            };
            let bitstream = video.bitstream.as_mut().expect("the probe read the frames");
            bitstream.hdr10plus_version = Some(version);
            probe
        };
        let none = HdrMetadataFiles::new();
        let encoded_into = |probe: &MediaInfo, codec| {
            let edits = [VideoEdit::Encode(true), VideoEdit::Codec(codec, None)];
            applied(probe, &none, &edits)
        };

        // no pass reads the frames' HDR10+ at application version 0, so an
        // encode loses it
        let version_0 = at_version(0);
        let unset = VideoIntents::default();
        assert_eq!(hdr10plus_summary(&version_0, &unset), "kept");
        for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
            let encoded = encoded_into(&version_0, codec);
            let summary = hdr10plus_summary(&version_0, &encoded);
            assert_eq!(summary, "dropped", "{codec:?}");
        }
        let version_1 = at_version(1);
        let encoded = encoded_into(&version_1, VideoCodec::Av1);
        assert_eq!(hdr10plus_summary(&version_1, &encoded), "kept");
    }

    #[test]
    fn a_pick_of_the_encoder_on_a_gpu_of_another_scale_restarts_the_quality() {
        let vaapi = |hevc_start| EncodeOnPick {
            encoder: VideoEncoder::Vaapi,
            gpu: Some("GPU".to_owned()),
            codecs: vec![(VideoCodec::Hevc, hevc_start)],
        };
        let quality = |video: &VideoIntents| {
            let encode = video.encode.as_ref();
            encode.and_then(|encode| encode.settings.quality())
        };
        // VA-API on an Intel GPU starts at Quick Sync's ICQ
        let encoded = apply(None, VideoEdit::Encode(true));
        let intel = apply(Some(encoded), VideoEdit::EncodeOn(vaapi(14), None));
        assert_eq!(quality(&intel), Some(14));
        let typed = apply(Some(intel), VideoEdit::Quality(24));

        // a GPU on the same scale keeps the typed quality
        let same_scale = apply(
            Some(typed.clone()),
            VideoEdit::EncodeOn(vaapi(14), Some(14)),
        );
        assert_eq!(quality(&same_scale), Some(24));
        let amd = apply(Some(typed), VideoEdit::EncodeOn(vaapi(17), Some(14)));
        assert_eq!(quality(&amd), Some(17));
    }

    #[test]
    fn a_pick_of_the_encoder_on_a_gpu_without_the_codec_restarts_it_at_hevc() {
        let nvenc = |gpu: &str, codecs: &[(VideoCodec, u8)]| EncodeOnPick {
            encoder: VideoEncoder::Nvenc,
            gpu: Some(gpu.to_owned()),
            codecs: codecs.to_vec(),
        };
        // each GPU starts away from NVENC's own starts, 22 and 27
        let blackwell = nvenc("RTX 5060", &[(VideoCodec::Hevc, 24), (VideoCodec::Av1, 30)]);
        let ampere = nvenc("RTX 3090", &[(VideoCodec::Hevc, 23)]);
        let encode = |video: &VideoIntents| {
            let encode = video.encode.as_ref();
            encode.and_then(|e| Some((e.codec, e.settings.quality()?)))
        };

        // AV1 starts at the GPU's start of AV1
        let encoded = apply(None, VideoEdit::Encode(true));
        let on_blackwell = apply(Some(encoded), VideoEdit::EncodeOn(blackwell.clone(), None));
        let to_av1 = VideoEdit::Codec(VideoCodec::Av1, Some(30));
        let av1 = apply(Some(on_blackwell), to_av1);
        assert_eq!(encode(&av1), Some((VideoCodec::Av1, 30)));
        let typed = apply(Some(av1), VideoEdit::Quality(33));

        // the same GPU picked again keeps the typed quality. A GPU of the same
        // encoder without AV1 takes the encode back to HEVC, at its start
        let repick = |pick| apply(Some(typed.clone()), VideoEdit::EncodeOn(pick, Some(30)));
        assert_eq!(encode(&repick(blackwell)), Some((VideoCodec::Av1, 33)));
        assert_eq!(encode(&repick(ampere)), Some((VideoCodec::Hevc, 23)));
    }

    #[test]
    fn the_crop_and_the_size_are_set_on_an_encode_that_is_on() {
        let hd = ScaleToFit {
            width: 1280,
            height: 720,
        };
        let edits = [
            VideoEdit::Encode(true),
            VideoEdit::CropSide(Side::Top, 276),
            VideoEdit::CropSide(Side::Bottom, 276),
            VideoEdit::Scale(Some(hd)),
        ];
        let video = (edits.into_iter()).fold(None, |video, edit| Some(apply(video, edit)));
        let encode = video.as_ref().and_then(|video| video.encode.as_ref());
        let crop = encode.and_then(|encode| encode.crop);
        assert_eq!(crop.map(PictureCrop::offsets), Some([0, 0, 276, 276]));
        assert_eq!(encode.and_then(|encode| encode.scale), Some(hd));

        // a detection that finds no bars takes the crop back
        let detected = apply(video, VideoEdit::Crop(None));
        assert_eq!(detected.encode.map(|encode| encode.crop), Some(None));

        let off = apply(None, VideoEdit::CropSide(Side::Top, 276));
        assert_eq!(off.encode, None);
    }

    #[test]
    fn a_typed_size_is_the_box_the_picture_is_scaled_down_to_fit_in() {
        let scale = |video: &VideoIntents| video.encode.as_ref().and_then(|encode| encode.scale);
        let fit = |width, height| Some(ScaleToFit { width, height });

        // the fixture's picture is 1920 by 1080, and a field that was not
        // typed in holds the picture's own side
        let encoded = apply(None, VideoEdit::Encode(true));
        let narrower = apply(Some(encoded), VideoEdit::ScaleWidth(1280));
        assert_eq!(scale(&narrower), fit(1280, 1080));
        let boxed = apply(Some(narrower), VideoEdit::ScaleHeight(720));
        assert_eq!(scale(&boxed), fit(1280, 720));

        // a box the picture already fits in scales nothing
        let wide = apply(Some(boxed), VideoEdit::ScaleWidth(1920));
        assert_eq!(scale(&wide), fit(1920, 720));
        let whole = apply(Some(wide), VideoEdit::ScaleHeight(1080));
        assert_eq!(scale(&whole), None);
    }

    #[test]
    fn the_parallelism_picker_sets_svt_av1_s_level_or_leaves_it_to_svt_av1() {
        let encoded = apply(None, VideoEdit::Encode(true));
        let av1 = apply(Some(encoded), VideoEdit::Codec(VideoCodec::Av1, None));
        let level = |video: &VideoIntents| {
            let encode = video.encode.as_ref();
            encode.and_then(|encode| encode.settings.parallelism())
        };
        let set = apply(Some(av1), VideoEdit::Parallelism(Some(3)));
        assert_eq!(level(&set), Some(3));
        let auto = apply(Some(set), VideoEdit::Parallelism(None));
        assert_eq!(level(&auto), None);
    }

    #[test]
    fn picking_the_codec_that_is_set_keeps_its_quality_and_preset() {
        let encoded = apply(None, VideoEdit::Encode(true));
        let tuned = apply(Some(encoded), VideoEdit::Quality(22));
        let hevc = VideoEdit::Codec(VideoCodec::Hevc, None);
        let picked_again = apply(Some(tuned.clone()), hevc);
        assert_eq!(picked_again, tuned);
    }

    #[test]
    fn a_number_field_reads_a_number_and_an_empty_field_as_zero() {
        assert_eq!(typed_number("280"), Some(280));
        assert_eq!(typed_number(""), Some(0));
        assert_eq!(typed_number("x"), None);
        assert_eq!(typed_number("70000"), None);
    }
}
