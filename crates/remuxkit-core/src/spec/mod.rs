#[cfg(test)]
mod chapter_export_tests;
mod chapters;
#[cfg(test)]
mod chapters_tests;
mod encoder_parameters;
mod fel;
#[cfg(test)]
mod ipt_picture_tests;
mod track;
mod transform;
mod validate;
mod validate_video_encode;
#[cfg(test)]
mod validate_video_encode_tests;
mod video_encode;

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub use muxkit::Edit;

use crate::chapter_file::{self, ChapterFiles};
use crate::ops::STAGING_SUFFIX;
use crate::probe::{
    self, HdrMetadataFile, HdrMetadataFileError, MediaInfo, Track, TrackCommon, TrackKind,
};

pub use chapters::{
    ChapterChange, ChapterPlan, ChapterRow, EditedRow, ListedChapters, MOST_MARKS, OutputChapters,
    clear_names, marks_every, name_by_number,
};
pub use encoder_parameters::{EncoderParameters, Parameter, starting_parameters};
pub use fel::{FelUse, bake_measures_hdr10plus};
pub(crate) use fel::{
    bakes_both_layers, bakes_fel, default_fel_use, fel_expands_brightness, has_bakeable_layers,
    has_mel, mp4_bake_refusal,
};
pub use track::{InvalidTrackRef, TrackFlag, TrackRef};
pub use transform::{
    ActiveArea, AudioCodec, AudioEncode, AudioIntents, CmVersion, DolbyVision, Downmix, DvTarget,
    Encode, Hdr10Plus, Intents, KeptRpus, Level6, Offer, PeakSource, Rates, Rational, RpuSource,
    SubtitleIntents, Takes, TrackSync, TrackTransform, VideoIntents, carries_hdr10plus,
    carries_rpu, class_offers, default_layout, encode_allows_metadata_changes, encode_rules_out,
    ipt_picture, kbps_label, kept_rpus, offers, output_codec, quality_label, starting_rpu,
    target_for_named_profile, targets, webm_rules_out, written_stream_targets,
};
pub(crate) use transform::{
    carries_rpu_or_hdr10plus, drops_own_rpus_for_webm, encode_carries_dynamic_metadata,
    encode_carries_own_hdr10plus, encode_carries_own_rpus, gains_record, has_dolby_vision,
    has_hdr10plus, implied_dolby_vision, is_hlg, is_pq, is_wide_gamut, rpu_of_source,
    rpus_without_record, transfer_is, unread_hdr10plus_version,
};
pub(crate) use validate::muxer_refusal;
pub use validate::{MeasureBlocker, SpecError, exceeds_flac};
pub use validate_video_encode::{expert_parameter_problems, worded_parameter_problems};
pub(crate) use video_encode::{CodecEncoder, container_refuses_encode, encodes_video_of};
pub use video_encode::{
    EncoderSettings, NvencPreset, PictureCrop, Preset, QualityScale, SVT_AV1_PARALLELISM,
    ScaleToFit, VideoCodec, VideoEncode, VideoEncoder, X265Preset,
};

/// What each HDR metadata file a spec names holds, by path
pub type HdrMetadataFiles = HashMap<PathBuf, Result<HdrMetadataFile, HdrMetadataFileError>>;

/// Every HDR metadata file `spec` names, read now. An RPU file is read as
/// [`probe::rpu_file`] reads it and a JSON file as [`probe::hdr10plus_file`]
/// does
pub fn read_hdr_metadata_files(spec: &RemuxSpec) -> HdrMetadataFiles {
    let rpus = spec.rpu_files().map(|path| (path, probe::rpu_file(path)));
    let jsons = spec
        .hdr10plus_files()
        .map(|path| (path, probe::hdr10plus_file(path)));

    rpus.chain(jsons)
        .map(|(path, read)| (path.to_owned(), read))
        .collect()
}

/// The chapter file `spec` names, read now
pub fn read_chapter_files(spec: &RemuxSpec) -> ChapterFiles {
    let named = spec.chapters.file().into_iter();

    named
        .map(|path| (path.to_owned(), chapter_file::read(path)))
        .collect()
}

/// A declarative description of the desired output: what the plan
/// compiles and the job realizes
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemuxSpec {
    pub input: PathBuf,
    /// Files inserted tracks come from
    #[serde(default)]
    pub extras: Vec<PathBuf>,
    /// output destination
    pub destination: Destination,
    /// Replace what exists at any path the job writes
    #[serde(default)]
    pub overwrite: bool,
    /// Paths whose file the job may replace though `overwrite` is off. A
    /// dialog asked for each of them
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replace: Vec<PathBuf>,
    /// Container title
    #[serde(default)]
    pub title: Edit<String>,
    /// The kept tracks; the order here is the output track order
    pub tracks: Vec<TrackSelection>,
    #[serde(default)]
    pub chapters: ChapterPlan,
    #[serde(default)]
    pub attachments: Vec<AttachmentSelection>,
    /// Tracks written to files of their own
    #[serde(default)]
    pub extracts: Vec<Extraction>,
    /// Transformations applied to tracks
    #[serde(default)]
    pub transforms: Vec<TrackTransform>,
}

/// Where a realized spec lands
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    /// Remux into a new file
    NewFile { path: PathBuf },
    /// Apply the edits to the source file itself; only metadata edits
    /// qualify
    InPlace,
    /// The source is left alone and no copy is written: only the
    /// extractions happen
    Untouched,
}

impl Destination {
    pub fn new_file(path: impl Into<PathBuf>) -> Destination {
        Destination::NewFile { path: path.into() }
    }

    pub fn in_place(&self) -> bool {
        matches!(self, Destination::InPlace)
    }

    /// Whether the job writes a container at all
    pub fn writes_container(&self) -> bool {
        !matches!(self, Destination::Untouched)
    }
}

/// The file that holds the output's copy of a track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrittenInto {
    /// A Matroska file written anew. It records the track's Dolby Vision
    Matroska,
    /// A WebM file written anew. It holds no Dolby Vision record: remuxkit's
    /// muxer writes none into it
    Webm,
    /// No container written anew: a file of the track's own, such as its
    /// stream or its RPUs alone. Neither holds a record
    OwnFile,
}

/// One kept track and the edits applied to it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackSelection {
    /// The file id: 0 = the input, n = `extras[n-1]`
    #[serde(default)]
    pub source: usize,
    /// The track id (file order; equals the ffprobe stream index)
    pub id: u64,
    /// 0 = the track itself, n = the nth track derived from it
    #[serde(default, skip_serializing_if = "track::is_zero")]
    pub derived: u16,
    pub kind: TrackKind,
    /// Matroska track UID, for staleness checks at validation time
    #[serde(default)]
    pub uid: Option<u64>,
    /// `None` = leave the flag as-is
    #[serde(default)]
    pub default: Option<bool>,
    /// `None` = leave the flag as-is
    #[serde(default)]
    pub forced: Option<bool>,
    #[serde(default)]
    pub hearing_impaired: Option<bool>,
    #[serde(default)]
    pub visual_impaired: Option<bool>,
    #[serde(default)]
    pub commentary: Option<bool>,
    #[serde(default)]
    pub original: Option<bool>,
    #[serde(default)]
    pub text_descriptions: Option<bool>,
    /// `None` = leave the language as-is
    #[serde(default)]
    pub language: Option<String>,
    /// Track name
    #[serde(default)]
    pub name: Edit<String>,
}

impl TrackSelection {
    /// The edit for `flag`; `None` = leave as-is
    pub fn flag(&self, flag: TrackFlag) -> Option<bool> {
        *self.flag_ref(flag)
    }

    pub fn flag_mut(&mut self, flag: TrackFlag) -> &mut Option<bool> {
        match flag {
            TrackFlag::Default => &mut self.default,
            TrackFlag::Forced => &mut self.forced,
            TrackFlag::HearingImpaired => &mut self.hearing_impaired,
            TrackFlag::VisualImpaired => &mut self.visual_impaired,
            TrackFlag::Commentary => &mut self.commentary,
            TrackFlag::Original => &mut self.original,
            TrackFlag::TextDescriptions => &mut self.text_descriptions,
        }
    }

    fn flag_ref(&self, flag: TrackFlag) -> &Option<bool> {
        match flag {
            TrackFlag::Default => &self.default,
            TrackFlag::Forced => &self.forced,
            TrackFlag::HearingImpaired => &self.hearing_impaired,
            TrackFlag::VisualImpaired => &self.visual_impaired,
            TrackFlag::Commentary => &self.commentary,
            TrackFlag::Original => &self.original,
            TrackFlag::TextDescriptions => &self.text_descriptions,
        }
    }
}

/// One entry of the output's attachment set
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentSelection {
    /// An input attachment, by its id
    Keep(u64),
    /// A file attached to the output
    Attach {
        path: PathBuf,
        /// Stored name; the file's own when `None`. Cover art gets a
        /// reserved name here (`cover.jpg`, `cover_land.png`)
        #[serde(default)]
        name: Option<String>,
    },
}

/// A part of the job's files written to a file of its own
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Extraction {
    Track {
        track: TrackRef,
        path: PathBuf,
    },
    /// An input attachment, by its id
    Attachment {
        id: u64,
        path: PathBuf,
    },
    /// The RPUs of a video track
    Rpu {
        track: TrackRef,
        path: PathBuf,
    },
    /// The HDR10+ metadata of a video track
    Hdr10Plus {
        track: TrackRef,
        path: PathBuf,
    },
    /// The chapters the output holds, as a chapter file. They are the
    /// input's where the job writes no output. A path that ends in `.xml`
    /// takes Matroska's chapter XML, and any other the simple text format
    Chapters {
        path: PathBuf,
    },
}

/// What an extraction reads
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub enum ExtractRef {
    Track(TrackRef),
    Attachment(u64),
    Rpu(TrackRef),
    Hdr10Plus(TrackRef),
    Chapters,
}

impl std::fmt::Display for ExtractRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtractRef::Track(track) => write!(f, "track {track}"),
            ExtractRef::Attachment(id) => write!(f, "attachment {id}"),
            ExtractRef::Rpu(track) => write!(f, "the RPUs of track {track}"),
            ExtractRef::Hdr10Plus(track) => write!(f, "the HDR10+ of track {track}"),
            ExtractRef::Chapters => write!(f, "the chapters"),
        }
    }
}

impl ExtractRef {
    /// The track the extraction reads. `None` for an attachment and for
    /// the chapters
    pub fn track(self) -> Option<TrackRef> {
        match self {
            ExtractRef::Track(track) | ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track) => {
                Some(track)
            }
            ExtractRef::Attachment(_) | ExtractRef::Chapters => None,
        }
    }
}

impl Extraction {
    pub fn track(track: TrackRef, path: impl Into<PathBuf>) -> Extraction {
        Extraction::Track {
            track,
            path: path.into(),
        }
    }

    pub fn attachment(id: u64, path: impl Into<PathBuf>) -> Extraction {
        Extraction::Attachment {
            id,
            path: path.into(),
        }
    }

    pub fn rpu(track: TrackRef, path: impl Into<PathBuf>) -> Extraction {
        Extraction::Rpu {
            track,
            path: path.into(),
        }
    }

    pub fn hdr10plus(track: TrackRef, path: impl Into<PathBuf>) -> Extraction {
        Extraction::Hdr10Plus {
            track,
            path: path.into(),
        }
    }

    pub fn chapters(path: impl Into<PathBuf>) -> Extraction {
        Extraction::Chapters { path: path.into() }
    }

    pub fn subject(&self) -> ExtractRef {
        match self {
            Extraction::Track { track, .. } => ExtractRef::Track(*track),
            Extraction::Attachment { id, .. } => ExtractRef::Attachment(*id),
            Extraction::Rpu { track, .. } => ExtractRef::Rpu(*track),
            Extraction::Hdr10Plus { track, .. } => ExtractRef::Hdr10Plus(*track),
            Extraction::Chapters { .. } => ExtractRef::Chapters,
        }
    }

    /// Whether the file holds a track's HDR metadata rather than its stream.
    pub fn is_hdr_metadata(&self) -> bool {
        matches!(self, Extraction::Rpu { .. } | Extraction::Hdr10Plus { .. })
    }

    pub fn path(&self) -> &Path {
        match self {
            Extraction::Track { path, .. }
            | Extraction::Attachment { path, .. }
            | Extraction::Rpu { path, .. }
            | Extraction::Hdr10Plus { path, .. }
            | Extraction::Chapters { path } => path,
        }
    }

    pub fn path_mut(&mut self) -> &mut PathBuf {
        match self {
            Extraction::Track { path, .. }
            | Extraction::Attachment { path, .. }
            | Extraction::Rpu { path, .. }
            | Extraction::Hdr10Plus { path, .. }
            | Extraction::Chapters { path } => path,
        }
    }

    /// Every file the extraction writes, by the codec the output of `spec`
    /// carries for its track: a VobSub track's `.idx` and `.sub` whatever
    /// extension its path carries, one file otherwise
    pub fn files(&self, spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<PathBuf> {
        crate::ops::extract::files(spec, self, probes)
    }

    /// Point the path at the file the extraction writes first: VobSub's
    /// `.idx`, whatever extension the path was given
    pub fn normalise_path(&mut self, spec: &RemuxSpec, probes: &[MediaInfo]) {
        let mut files = self.files(spec, probes);
        *self.path_mut() = files.swap_remove(0);
    }

    /// The file id the extraction reads
    pub fn source(&self) -> usize {
        match self {
            Extraction::Track { track, .. }
            | Extraction::Rpu { track, .. }
            | Extraction::Hdr10Plus { track, .. } => track.source,
            Extraction::Attachment { .. } | Extraction::Chapters { .. } => 0,
        }
    }
}

impl RemuxSpec {
    /// The identity remux, into a new file
    pub fn keeping_all(
        info: &MediaInfo,
        input: impl Into<PathBuf>,
        output: impl Into<PathBuf>,
    ) -> RemuxSpec {
        RemuxSpec::keeping_all_to(info, input, Destination::new_file(output))
    }

    /// The identity spec towards `destination`
    pub fn keeping_all_to(
        info: &MediaInfo,
        input: impl Into<PathBuf>,
        destination: Destination,
    ) -> RemuxSpec {
        RemuxSpec {
            input: input.into(),
            extras: Vec::new(),
            destination,
            overwrite: false,
            replace: Vec::new(),
            title: Edit::Keep,
            tracks: info
                .tracks
                .iter()
                .filter_map(TrackSelection::keeping)
                .collect(),
            chapters: ChapterPlan::Keep,
            attachments: info
                .attachments
                .iter()
                .map(|a| AttachmentSelection::Keep(a.id))
                .collect(),
            extracts: Vec::new(),
            transforms: Vec::new(),
        }
    }

    /// The intents on `track`, if the spec has any
    pub fn transform(&self, track: TrackRef) -> Option<&Intents> {
        self.transforms
            .iter()
            .find(|t| t.track == track)
            .map(|t| &t.intents)
    }

    /// Every derived track the spec names, as a kept track, an extraction
    /// or a transform. Each is listed once, in the order of the refs
    pub fn derived_tracks(&self) -> Vec<TrackRef> {
        let kept = self.tracks.iter().map(TrackSelection::track_ref);
        let extracted = self.extracts.iter().filter_map(|e| e.subject().track());
        let transformed = self.transforms.iter().map(|t| t.track);
        let derived: BTreeSet<TrackRef> = kept
            .chain(extracted)
            .chain(transformed)
            .filter(|track| track.is_derived())
            .collect();

        derived.into_iter().collect()
    }

    /// Keeps `track`, a derived track, with every edit left at `Keep`. Its
    /// selection is inserted after the selection of its source track, and
    /// after the derived tracks of that track with a lower number. When
    /// the spec keeps none of those, the selection is appended.
    ///
    /// [`SpecError::UnknownTrack`] when `probes` hold no source track for
    /// it, and [`SpecError::DuplicateTrack`] when the spec keeps it already
    pub fn keep_derived(&mut self, track: TrackRef, probes: &[MediaInfo]) -> Result<(), SpecError> {
        let source_track = probes.get(track.source).and_then(|probe| {
            let is_source = |c: &TrackCommon| u64::from(c.index) == track.id;
            (probe.tracks.iter()).find(|t| t.common().is_some_and(is_source))
        });
        let selection = source_track
            .and_then(|source_track| TrackSelection::keeping_derived(track, source_track))
            .ok_or(SpecError::UnknownTrack { track })?;
        if self.track_mut(track).is_some() {
            return Err(SpecError::DuplicateTrack { track });
        }

        let comes_before =
            |t: &TrackSelection| t.track_ref().base() == track.base() && t.derived < track.derived;
        let at = (self.tracks.iter().rposition(comes_before)).map_or(self.tracks.len(), |i| i + 1);
        self.tracks.insert(at, selection);

        Ok(())
    }

    /// The input attachment ids the output keeps
    pub fn kept_attachments(&self) -> impl Iterator<Item = u64> {
        self.attachments.iter().filter_map(|a| match a {
            AttachmentSelection::Keep(id) => Some(*id),
            AttachmentSelection::Attach { .. } => None,
        })
    }

    /// The files attached to the output, with their stored-name overrides
    pub fn attached_files(&self) -> impl Iterator<Item = (&Path, Option<&str>)> {
        self.attachments.iter().filter_map(|a| match a {
            AttachmentSelection::Attach { path, name } => Some((path.as_path(), name.as_deref())),
            AttachmentSelection::Keep(_) => None,
        })
    }

    /// Borrow every selectable track of the file at `path`, described by
    /// `info`, after the tracks already kept. A path already among the
    /// extras is reused, and a track already kept is not doubled. Returns
    /// the file's source id, or `None` for a file with nothing to borrow,
    /// which is left out
    pub fn add_extra(&mut self, path: PathBuf, info: &MediaInfo) -> Option<usize> {
        if !info
            .tracks
            .iter()
            .any(|t| TrackSelection::keeping(t).is_some())
        {
            return None;
        }

        let source = match self.extras.iter().position(|p| same_path(p, &path)) {
            Some(at) => at + 1,
            None => {
                self.extras.push(path);
                self.extras.len()
            }
        };

        for selection in info
            .tracks
            .iter()
            .filter_map(|t| TrackSelection::keeping_from(source, t))
        {
            if self.track_mut(selection.track_ref()).is_none() {
                self.tracks.push(selection);
            }
        }

        Some(source)
    }

    /// Drop the extras nothing reads, renumbering the rest.
    pub fn prune_extras(&mut self) {
        let referenced: Vec<usize> = (1..=self.extras.len())
            .filter(|source| self.reads(*source))
            .collect();
        if referenced.len() == self.extras.len() {
            return;
        }

        self.extras = referenced
            .iter()
            .map(|&source| self.extras[source - 1].clone())
            .collect();
        let renumber = |source: &mut usize| {
            if let Some(at) = referenced.iter().position(|s| s == source) {
                *source = at + 1;
            }
        };
        for t in &mut self.tracks {
            renumber(&mut t.source);
        }
        for e in &mut self.extracts {
            if let Extraction::Track { track, .. }
            | Extraction::Rpu { track, .. }
            | Extraction::Hdr10Plus { track, .. } = e
            {
                renumber(&mut track.source);
            }
        }
        for t in &mut self.transforms {
            renumber(&mut t.track.source);
        }
    }

    /// The container the job leaves behind: the new file, else the source,
    /// edited in place or left untouched
    pub fn target(&self) -> &Path {
        match &self.destination {
            Destination::NewFile { path } => path,
            Destination::InPlace | Destination::Untouched => &self.input,
        }
    }

    pub fn in_place(&self) -> bool {
        self.destination.in_place()
    }

    /// The file behind file id `source`
    pub fn source_path(&self, source: usize) -> Option<&Path> {
        match source {
            0 => Some(&self.input),
            n => self.extras.get(n - 1).map(PathBuf::as_path),
        }
    }

    /// Every source file of the job, in file id order
    pub fn sources(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.input.as_path()).chain(self.extras.iter().map(PathBuf::as_path))
    }

    /// Sources that will actually be read during the processing
    pub fn read_sources(&self) -> impl Iterator<Item = &Path> {
        self.sources()
            .enumerate()
            .filter(|(source, _)| *source == 0 || self.reads(*source))
            .map(|(_, path)| path)
    }

    /// Whether an extraction carries a change to `track`
    pub fn extraction_carries(&self, track: TrackRef, metadata: Option<ExtractRef>) -> bool {
        self.extracts.iter().any(|e| {
            let subject = e.subject();
            subject == ExtractRef::Track(track) || Some(subject) == metadata
        })
    }

    /// Whether the container written anew keeps `track`
    pub(crate) fn new_file_keeps(&self, track: TrackRef) -> bool {
        matches!(self.destination, Destination::NewFile { .. })
            && self.tracks.iter().any(|t| t.track_ref() == track)
    }

    /// Whether the job writes the stream of `track`: the container written
    /// anew keeps it, or it is extracted as a file of its own. An extraction
    /// of its metadata alone writes no stream
    pub(crate) fn writes_stream(&self, track: TrackRef) -> bool {
        self.new_file_keeps(track) || self.extraction_carries(track, None)
    }

    /// The file that holds the output's copy of `track`
    pub fn written_into(&self, track: TrackRef) -> WrittenInto {
        match self.new_file_keeps(track) {
            true if wants_webm(self.target()) => WrittenInto::Webm,
            true => WrittenInto::Matroska,
            false => WrittenInto::OwnFile,
        }
    }

    /// Whether a WebM file written anew keeps `track`. Such a file holds
    /// no Dolby Vision record
    pub fn keeps_in_webm(&self, track: TrackRef) -> bool {
        self.written_into(track) == WrittenInto::Webm
    }

    /// Whether the extractions carry every intent of `intents`
    pub fn extractions_carry(&self, track: TrackRef, intents: &Intents) -> bool {
        match intents {
            Intents::Video(set) => {
                let dolby_vision = set.dolby_vision.is_none()
                    || self.extraction_carries(track, Some(ExtractRef::Rpu(track)));
                let hdr10plus = set.hdr10plus.is_none()
                    || self.extraction_carries(track, Some(ExtractRef::Hdr10Plus(track)));
                // only the track's own extraction holds its encode
                let encode = set.encode.is_none() || self.extraction_carries(track, None);

                dolby_vision && hdr10plus && encode
            }
            Intents::Audio(_) | Intents::Subtitle(_) => self.extraction_carries(track, None),
        }
    }

    /// The RPU files the transforms read
    pub fn rpu_files(&self) -> impl Iterator<Item = &Path> {
        self.transforms
            .iter()
            .filter_map(|t| t.intents.video()?.rpu_file())
    }

    /// The HDR10+ JSON files the transforms read
    pub fn hdr10plus_files(&self) -> impl Iterator<Item = &Path> {
        self.transforms
            .iter()
            .filter_map(|t| t.intents.video())
            .flat_map(|video| [video.generate_file(), video.hdr10plus_file()])
            .flatten()
    }

    /// Every HDR metadata file the transforms read
    pub fn hdr_metadata_files(&self) -> impl Iterator<Item = &Path> {
        self.rpu_files().chain(self.hdr10plus_files())
    }

    /// Whether a kept track or an extraction reads file `source`
    fn reads(&self, source: usize) -> bool {
        self.tracks.iter().any(|t| t.source == source)
            || self.extracts.iter().any(|e| e.source() == source)
    }

    /// Whether the job may replace a file at `path`
    pub fn may_replace(&self, path: &Path) -> bool {
        self.overwrite || self.replace.iter().any(|p| same_path(p, path))
    }

    /// The selection for `track`, if it is part of this spec
    pub fn track(&self, track: TrackRef) -> Option<&TrackSelection> {
        self.tracks.iter().find(|t| t.track_ref() == track)
    }

    /// The selection for `track`, if it is part of this spec
    pub fn track_mut(&mut self, track: TrackRef) -> Option<&mut TrackSelection> {
        self.tracks.iter_mut().find(|t| t.track_ref() == track)
    }

    /// Reduce and reorder the selection to exactly `tracks`, in that order.
    pub fn select_tracks(&mut self, tracks: &[TrackRef]) -> Result<(), SpecError> {
        let mut selected = Vec::with_capacity(tracks.len());
        for track in tracks {
            match self.tracks.iter().find(|t| t.track_ref() == *track) {
                Some(t) => selected.push(t.clone()),
                None => return Err(SpecError::UnknownTrack { track: *track }),
            }
        }

        self.tracks = selected;
        Ok(())
    }

    /// Make `track` the default of its class: its flag is set, every other
    /// selected track of the same class is explicitly demoted.
    /// [`SpecError::NotSelected`] when `track` is not part of the selection
    pub fn make_default(&mut self, track: TrackRef) -> Result<(), SpecError> {
        let Some(kind) = self.track_mut(track).map(|t| t.kind) else {
            return Err(SpecError::NotSelected { track });
        };

        for t in &mut self.tracks {
            if t.kind == kind {
                t.default = Some(t.track_ref() == track);
            }
        }

        Ok(())
    }

    /// A borrowed track flagged default in its file yields to the input's
    /// default of the class
    pub fn yield_borrowed_defaults(&mut self, probes: &[MediaInfo]) {
        for i in 0..self.tracks.len() {
            let t = &self.tracks[i];
            if t.source == 0 || !t.is_default(probes) {
                continue;
            }

            let taken =
                self.tracks.iter().enumerate().any(|(j, o)| {
                    o.kind == t.kind && (o.source == 0 || j < i) && o.is_default(probes)
                });
            if taken {
                self.tracks[i].default = Some(false);
            }
        }
    }
}

impl TrackSelection {
    /// The flag as the spec has it: either applied edit or the probed value
    pub fn is_default(&self, probes: &[MediaInfo]) -> bool {
        self.default.unwrap_or_else(|| {
            probes
                .get(self.source)
                .and_then(|p| p.track(self.id))
                // the default flag of a derived track starts off
                .is_some_and(|(_, c)| !self.track_ref().is_derived() && c.default)
        })
    }

    /// The identity selection for `track` of the input
    pub fn keeping(track: &Track) -> Option<TrackSelection> {
        TrackSelection::keeping_from(0, track)
    }

    /// The identity selection for `track` of file `source`
    pub fn keeping_from(source: usize, track: &Track) -> Option<TrackSelection> {
        let kind = track.kind()?;
        let common = track.common()?;
        Some(TrackSelection {
            source,
            id: u64::from(common.index),
            derived: 0,
            kind,
            uid: common.uid,
            default: None,
            forced: None,
            hearing_impaired: None,
            visual_impaired: None,
            commentary: None,
            original: None,
            text_descriptions: None,
            language: None,
            name: Edit::Keep,
        })
    }

    /// The selection of `track`, a derived track, with every edit left at
    /// `Keep`. `source_track` is the probed track it is derived from. The
    /// selection has no UID, because no file holds the track yet
    pub fn keeping_derived(track: TrackRef, source_track: &Track) -> Option<TrackSelection> {
        Some(TrackSelection {
            derived: track.derived,
            uid: None,
            ..TrackSelection::keeping_from(track.source, source_track)?
        })
    }

    pub fn track_ref(&self) -> TrackRef {
        TrackRef {
            source: self.source,
            id: self.id,
            derived: self.derived,
        }
    }
}

/// The values of a derived track before the edits of its selection. They
/// are the values of `source`, the track it is derived from. Its default
/// flag is off. Its name, UID, number, size, bit rate and frame count are
/// unset, because no file holds the track yet. So is what an MP4 reader
/// says of it
pub fn derived_baseline(source: &TrackCommon) -> TrackCommon {
    TrackCommon {
        title: None,
        default: false,
        uid: None,
        number: None,
        size_bytes: None,
        bit_rate: None,
        frames: None,
        mp4: None,
        fragmented: None,
        ..source.clone()
    }
}

/// The values that the `Keep` edits of `track` keep. `source` is the
/// probed track with the id of `track`. A track of a file keeps the
/// values of `source`. A derived track keeps its baseline
pub fn kept_values(track: TrackRef, source: &TrackCommon) -> Cow<'_, TrackCommon> {
    if track.is_derived() {
        Cow::Owned(derived_baseline(source))
    } else {
        Cow::Borrowed(source)
    }
}

/// The name an attached file is stored under: the given one, else the
/// file's own
pub fn attachment_name(path: &Path, name: Option<&str>) -> String {
    match name {
        Some(name) => name.to_owned(),
        None => path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
    }
}

/// Best-effort "same file" check without touching the filesystem
pub fn same_path(a: &Path, b: &Path) -> bool {
    // the common case, for which no path has to be made absolute
    a.as_os_str() == b.as_os_str() || path_key(a) == path_key(b)
}

/// What two paths of the same file have in common, by `same_path`: the
/// absolute path, without its case where the platform's file systems ignore
/// it
pub(crate) fn path_key(path: &Path) -> OsString {
    // `absolute("")` is an error, though an empty parent means the current
    // folder
    let path = match path.as_os_str().is_empty() {
        true => Path::new("."),
        false => path,
    };
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());

    if cfg!(any(windows, target_os = "macos")) {
        absolute.to_string_lossy().to_lowercase().into()
    } else {
        absolute.into_os_string()
    }
}

/// Whether `output` asks for a WebM file, seen through the staging path
pub fn wants_webm(output: &Path) -> bool {
    let name = output.as_os_str().to_string_lossy().to_ascii_lowercase();
    let name = name.strip_suffix(STAGING_SUFFIX).unwrap_or(&name);

    name.ends_with(".webm")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::PlanContext;
    // a test of another kind of file than Matroska sets its format
    use crate::testing::numbered_matroska_info as info;
    use crate::testing::{attachment, plan_context, subtitle, video};

    fn audio(index: u32, uid: Option<u64>) -> Track {
        let mut track = crate::testing::audio(index);
        track.common_mut().unwrap().uid = uid;
        track
    }

    #[test]
    fn keeping_all_selects_real_tracks_only() {
        let mut info = info(vec![
            video(0),
            audio(1, Some(7)),
            subtitle(2),
            Track::Other {
                index: 3,
                codec_type: "data".to_owned(),
            },
        ]);
        info.attachments.push(attachment(1));

        let spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");

        let picked: Vec<(u64, TrackKind)> = spec.tracks.iter().map(|t| (t.id, t.kind)).collect();
        assert_eq!(
            picked,
            vec![
                (0, TrackKind::Video),
                (1, TrackKind::Audio),
                (2, TrackKind::Subtitle),
            ]
        );
        assert_eq!(spec.tracks[1].uid, Some(7));
        assert_eq!(spec.title, Edit::Keep);
        assert_eq!(spec.chapters, ChapterPlan::Keep);
        assert_eq!(spec.attachments, vec![AttachmentSelection::Keep(1)]);
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
    }

    /// A kept track goes into a WebM file where the output's name ends in
    /// `.webm`, in any case. The staging suffix does not hide the extension
    #[test]
    fn a_webm_output_is_known_by_its_extension_through_the_staging_path() {
        let info = info(vec![video(0)]);
        let written_into = |output: &str| {
            let spec = RemuxSpec::keeping_all(&info, "in.mkv", output);
            spec.written_into(TrackRef::input(0))
        };

        assert_eq!(written_into("out.webm"), WrittenInto::Webm);
        assert_eq!(written_into("out.WebM.remuxkit-tmp"), WrittenInto::Webm);
        assert_eq!(written_into("out.mkv"), WrittenInto::Matroska);
    }

    #[test]
    fn spec_roundtrips_through_serde() {
        let info = info(vec![video(0), audio(1, Some(7))]);
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        spec.title = Edit::Set("New Title".to_owned());
        spec.tracks[1].default = Some(true);
        spec.tracks[1].name = Edit::Clear;
        spec.attachments = vec![
            AttachmentSelection::Keep(2),
            AttachmentSelection::Attach {
                path: "cover.png".into(),
                name: Some("cover.png".into()),
            },
        ];
        spec.extras.push("extra.mkv".into());
        spec.tracks[1].source = 1;
        spec.extracts
            .push(Extraction::track(TrackRef::new(1, 1), "extra.ac3"));
        spec.extracts.push(Extraction::attachment(2, "cover.png"));
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Audio(AudioIntents {
                sync: None,
                encode: Some(AudioEncode {
                    codec: AudioCodec::Opus,
                    bitrate_kbps: Some(256),
                    downmix: None,
                }),
            }),
        });

        let roundtrip = |spec: &RemuxSpec| {
            let json = serde_json::to_string(spec).unwrap();
            assert_eq!(serde_json::from_str::<RemuxSpec>(&json).unwrap(), *spec);
        };
        roundtrip(&spec);
        spec.destination = Destination::InPlace;
        roundtrip(&spec);
        spec.destination = Destination::Untouched;
        roundtrip(&spec);
    }

    #[test]
    fn spec_deserializes_with_defaults() {
        // hand-written presets may omit everything that has a default
        let spec: RemuxSpec = serde_json::from_str(
            r#"{
                "input": "in.mkv",
                "destination": {"new_file": {"path": "out.mkv"}},
                "tracks": [{"id": 0, "kind": "Video"}]
            }"#,
        )
        .unwrap();

        assert_eq!(spec.title, Edit::Keep);
        assert_eq!(spec.chapters, ChapterPlan::Keep);
        assert!(spec.attachments.is_empty());
        assert!(spec.extracts.is_empty());
        assert!(!spec.overwrite, "overwriting is opt-in");
        assert_eq!(spec.target(), Path::new("out.mkv"));
        assert!(spec.extras.is_empty());
        let t = &spec.tracks[0];
        assert_eq!(t.source, 0, "a bare track is the input's");
        assert_eq!((t.uid, t.default, t.forced), (None, None, None));
        assert_eq!((&t.language, &t.name), (&None, &Edit::Keep));

        // in place is a bare tag: no path to fabricate or ignore
        let spec: RemuxSpec = serde_json::from_str(
            r#"{
                "input": "in.mkv",
                "destination": "in_place",
                "tracks": [{"id": 0, "kind": "Video"}]
            }"#,
        )
        .unwrap();
        assert!(spec.in_place());
        assert_eq!(spec.target(), Path::new("in.mkv"));

        // so is untouched; an extraction spells its track out
        let spec: RemuxSpec = serde_json::from_str(
            r#"{
                "input": "in.mkv",
                "destination": "untouched",
                "tracks": [{"id": 0, "kind": "Video"}],
                "extracts": [{"track": {"track": {"source": 0, "id": 0}, "path": "in.hevc"}}]
            }"#,
        )
        .unwrap();
        assert!(!spec.destination.writes_container());
        assert_eq!(
            spec.extracts,
            [Extraction::track(TrackRef::input(0), "in.hevc")]
        );
    }

    #[test]
    fn select_tracks_reduces_and_reorders() {
        let info = info(vec![video(0), audio(1, None), subtitle(2)]);
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");

        spec.select_tracks(&[2, 0].map(TrackRef::input)).unwrap();
        let ids: Vec<u64> = spec.tracks.iter().map(|t| t.id).collect();
        assert_eq!(ids, [2, 0]);

        // an unknown id leaves the selection untouched
        assert_eq!(
            spec.select_tracks(&[0, 9].map(TrackRef::input)),
            Err(SpecError::UnknownTrack {
                track: TrackRef::input(9)
            })
        );
        let ids: Vec<u64> = spec.tracks.iter().map(|t| t.id).collect();
        assert_eq!(ids, [2, 0]);
    }

    #[test]
    fn make_default_is_exclusive_within_the_class() {
        let info = info(vec![video(0), audio(1, None), audio(2, None), subtitle(3)]);
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");

        spec.make_default(TrackRef::input(2)).unwrap();
        let defaults: Vec<Option<bool>> = spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(
            defaults,
            [None, Some(false), Some(true), None],
            "the sibling audio is demoted; video and subtitle are untouched"
        );

        assert_eq!(
            spec.make_default(TrackRef::input(9)),
            Err(SpecError::NotSelected {
                track: TrackRef::input(9)
            }),
            "an unselected id changes nothing"
        );
    }

    /// The input (video 0, audio 1) with `extra.mkv` (audio 0 with UID 9,
    /// subtitle 1) borrowed whole
    fn with_extra() -> (Vec<MediaInfo>, RemuxSpec) {
        let input = info(vec![video(0), audio(1, None)]);
        let extra = info(vec![audio(0, Some(9)), subtitle(1)]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        spec.extras.push("extra.mkv".into());
        spec.tracks.extend(
            extra
                .tracks
                .iter()
                .filter_map(|t| TrackSelection::keeping_from(1, t)),
        );
        (vec![input, extra], spec)
    }

    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn an_extra_is_the_same_source_in_any_case_spelling() {
        let input = info(vec![video(0)]);
        let extra = info(vec![audio(0, None)]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");

        assert_eq!(spec.add_extra("extra.mkv".into(), &extra), Some(1));
        assert_eq!(spec.add_extra("EXTRA.mkv".into(), &extra), Some(1));
        assert_eq!(spec.extras, [PathBuf::from("extra.mkv")]);
    }

    #[test]
    fn selection_edits_reach_across_sources() {
        let (_, mut spec) = with_extra();
        let borrowed = TrackRef::new(1, 0);

        // the extra's audio becomes the default: the input's is demoted
        spec.make_default(borrowed).unwrap();
        let defaults: Vec<Option<bool>> = spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(defaults, [None, Some(false), Some(true), None]);

        spec.track_mut(borrowed).unwrap().forced = Some(true);
        assert_eq!(spec.tracks[2].forced, Some(true));
        assert_eq!(spec.tracks[1].forced, None, "1 is another track");

        spec.select_tracks(&[borrowed, TrackRef::input(0)]).unwrap();
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(refs, [borrowed, TrackRef::input(0)]);
    }

    #[test]
    fn borrowed_defaults_yield_to_the_inputs() {
        let flagged = |mut track: Track| {
            track.common_mut().unwrap().default = true;
            track
        };
        let input = info(vec![video(0), flagged(audio(1, None))]);
        let extra = info(vec![flagged(audio(0, None)), flagged(audio(1, None))]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        spec.add_extra("extra.mkv".into(), &extra);
        spec.yield_borrowed_defaults(&[input.clone(), extra.clone()]);
        let defaults: Vec<Option<bool>> = spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(
            defaults,
            [None, None, Some(false), Some(false)],
            "the input keeps its default"
        );

        // an input without one: the first borrowed default stands
        let quiet = info(vec![video(0), audio(1, None)]);
        let mut spec = RemuxSpec::keeping_all(&quiet, "in.mkv", "out.mkv");
        spec.add_extra("extra.mkv".into(), &extra);
        spec.yield_borrowed_defaults(&[quiet, extra]);
        let defaults: Vec<Option<bool>> = spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(defaults, [None, None, None, Some(false)]);
    }

    #[test]
    fn pruning_drops_the_extras_nothing_borrows_from() {
        let input = info(vec![video(0)]);
        let first = info(vec![audio(0, None)]);
        let second = info(vec![subtitle(0)]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("a.ac3".into(), &first), Some(1));
        assert_eq!(spec.add_extra("b.srt".into(), &second), Some(2));

        spec.prune_extras();
        assert_eq!(spec.extras.len(), 2, "everything borrowed: no change");

        let intents = Intents::Video(VideoIntents::default());
        spec.transforms.push(TrackTransform {
            track: TrackRef::new(2, 0),
            intents: intents.clone(),
        });
        spec.tracks.retain(|t| t.source != 1);
        spec.prune_extras();
        assert_eq!(spec.extras, [PathBuf::from("b.srt")]);
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs,
            [TrackRef::input(0), TrackRef::new(1, 0)],
            "the survivor is renumbered"
        );
        assert_eq!(
            spec.transform(TrackRef::new(1, 0)),
            Some(&intents),
            "with its transform"
        );

        spec.tracks.retain(|t| t.source == 0);
        spec.prune_extras();
        assert_eq!(
            spec.extras,
            [] as [PathBuf; 0],
            "a transform holds no extra"
        );
        assert_eq!(spec.transforms[0].track, TrackRef::new(1, 0));
    }

    /// The first track derived from `track`. It copies every edit of
    /// `track`. It has no UID, because no file holds it yet
    fn derived_from(track: &TrackSelection) -> TrackSelection {
        TrackSelection {
            derived: 1,
            uid: None,
            ..track.clone()
        }
    }

    #[test]
    fn a_derived_selection_is_written_and_read_with_its_number() {
        let (_, mut spec) = with_extra();
        let first = TrackRef::input(1).nth_derived(1);
        let derived = derived_from(&spec.tracks[1]);
        assert_eq!(derived.track_ref(), first);
        spec.tracks.insert(2, derived);
        spec.extracts.push(Extraction::track(first, "in.ac3"));

        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json["tracks"][1].get("derived"), None, "left out at 0");
        assert_eq!(json["tracks"][2]["derived"], 1);
        assert_eq!(json["extracts"][0]["track"]["track"]["derived"], 1);
        assert_eq!(serde_json::from_value::<RemuxSpec>(json).unwrap(), spec);
    }

    #[test]
    fn pruning_renumbers_a_derived_track_with_its_source() {
        let input = info(vec![video(0)]);
        let first = info(vec![audio(0, None)]);
        let second = info(vec![audio(0, None)]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        spec.add_extra("a.ac3".into(), &first);
        spec.add_extra("b.ac3".into(), &second);
        let derived = derived_from(&spec.tracks[2]);
        spec.tracks.push(derived);

        // only the derived track still reads the second extra
        spec.tracks
            .retain(|t| t.source == 0 || t.track_ref().is_derived());
        spec.prune_extras();
        assert_eq!(spec.extras, [PathBuf::from("b.ac3")]);
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs,
            [TrackRef::input(0), TrackRef::new(1, 0).nth_derived(1)]
        );
    }

    #[test]
    fn a_derived_track_is_kept_after_its_source_track() {
        let (probes, mut spec) = with_extra();
        let audio = TrackRef::input(1);
        let (first, second) = (audio.nth_derived(1), audio.nth_derived(2));
        let refs = |spec: &RemuxSpec| -> Vec<TrackRef> {
            spec.tracks.iter().map(TrackSelection::track_ref).collect()
        };

        spec.keep_derived(second, &probes).unwrap();
        spec.keep_derived(first, &probes).unwrap();
        let borrowed = [TrackRef::new(1, 0), TrackRef::new(1, 1)];
        assert_eq!(
            refs(&spec),
            [
                TrackRef::input(0),
                audio,
                first,
                second,
                borrowed[0],
                borrowed[1]
            ]
        );
        assert_eq!(spec.derived_tracks(), [first, second]);
        let kept = spec.track_mut(first).unwrap();
        assert_eq!((kept.kind, kept.uid), (TrackKind::Audio, None));

        assert_eq!(
            spec.keep_derived(first, &probes),
            Err(SpecError::DuplicateTrack { track: first })
        );
        let unknown = TrackRef::input(9).nth_derived(1);
        assert_eq!(
            spec.keep_derived(unknown, &probes),
            Err(SpecError::UnknownTrack { track: unknown })
        );

        // with its source track dropped, it goes last
        spec.tracks.retain(|t| t.track_ref().base() != audio);
        spec.keep_derived(first, &probes).unwrap();
        assert_eq!(refs(&spec).last(), Some(&first));
    }

    #[test]
    fn a_derived_track_keeps_its_baseline_not_its_source_tracks_values() {
        let mut source = audio(1, Some(7));
        {
            let c = source.common_mut().unwrap();
            c.default = true;
            c.commentary = true;
            c.language = Some("eng".to_owned());
            c.title = Some("Main".to_owned());
            c.size_bytes = Some(1000);
        }
        let probe = info(vec![video(0), source]);
        let (_, common) = probe.track(1).unwrap();
        let derived = TrackRef::input(1).nth_derived(1);

        let baseline = kept_values(derived, common);
        assert!(!baseline.default && baseline.commentary);
        assert_eq!(baseline.language.as_deref(), Some("eng"));
        assert_eq!((&baseline.title, baseline.uid), (&None, None));
        assert_eq!(baseline.size_bytes, None);
        let own = kept_values(TrackRef::input(1), common);
        assert!(own.default && own.title.is_some() && own.uid == Some(7));

        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let probes = [probe];
        spec.keep_derived(derived, &probes).unwrap();
        let defaults: Vec<bool> = (spec.tracks.iter())
            .map(|t| t.is_default(&probes))
            .collect();
        assert_eq!(defaults, [false, true, false]);
    }

    #[test]
    fn add_extra_borrows_a_file_once() {
        let input = info(vec![video(0)]);
        let extra = info(vec![audio(0, None), subtitle(1)]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");

        assert_eq!(spec.add_extra("extra.mkv".into(), &extra), Some(1));
        assert_eq!(
            spec.add_extra("extra.mkv".into(), &extra),
            Some(1),
            "reused"
        );
        assert_eq!(spec.extras, [PathBuf::from("extra.mkv")]);
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs,
            [TrackRef::input(0), TrackRef::new(1, 0), TrackRef::new(1, 1)]
        );

        let subs = info(vec![subtitle(0)]);
        assert_eq!(spec.add_extra("subs.srt".into(), &subs), Some(2));
        assert_eq!(
            spec.add_extra("empty.mkv".into(), &info(vec![])),
            None,
            "nothing to borrow"
        );
        assert_eq!(spec.extras.len(), 2, "and not registered");
        assert_eq!(
            spec.validate(&PlanContext {
                sources: vec![input, extra, subs],
                ..PlanContext::default()
            }),
            Ok(())
        );
    }

    #[test]
    fn an_empty_folder_is_the_current_one() {
        assert!(same_path(Path::new(""), Path::new(".")));
        assert!(same_path(Path::new("a.srt"), Path::new("./a.srt")));
        assert!(!same_path(Path::new("a.srt"), Path::new("b/a.srt")));
    }

    #[test]
    fn the_metadata_files_are_read_as_the_set_names_them() {
        let video = TrackRef::input(0);
        let probe = info(vec![crate::testing::hdr10(0)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::Hdr10Plus {
                        peak: PeakSource::Histogram,
                        file: Some("scenes.json".into()),
                    },
                    ..DolbyVision::default()
                }),
                hdr10plus: Some(Hdr10Plus::File("other.json".into())),
                encode: None,
            }),
        });
        assert_eq!(spec.rpu_files().count(), 0);
        assert_eq!(
            spec.hdr10plus_files().collect::<Vec<_>>(),
            [Path::new("scenes.json"), Path::new("other.json")]
        );

        // neither exists, and each read says so under its path
        let files = read_hdr_metadata_files(&spec);
        assert_eq!(files.len(), 2);
        assert!(
            files
                .values()
                .all(|read| matches!(read, Err(HdrMetadataFileError::Io(_))))
        );

        let intents = spec.transform(video).cloned().unwrap();
        spec.extracts.push(Extraction::rpu(video, "out.rpu.bin"));
        assert!(!spec.extractions_carry(video, &intents));
        spec.extracts
            .push(Extraction::hdr10plus(video, "out.hdr10plus.json"));
        assert!(spec.extractions_carry(video, &intents));
        assert!(!spec.extractions_carry(TrackRef::input(1), &intents));
        assert_eq!(ExtractRef::Attachment(1).track(), None);
    }
}
