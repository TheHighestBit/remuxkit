use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::probe::{MediaInfo, Track, TrackCommon};

/// A declarative description of the desired remux output.
/// [`to_mkvmerge_args`](super::to_mkvmerge_args) compiles it.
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
    /// Container title
    #[serde(default)]
    pub title: Edit<String>,
    /// The kept tracks; the order here is the output track order
    pub tracks: Vec<TrackSelection>,
    #[serde(default = "yes")]
    pub keep_chapters: bool,
    #[serde(default)]
    pub attachments: Vec<AttachmentSelection>,
    /// Tracks written to files of their own
    #[serde(default)]
    pub extracts: Vec<Extraction>,
}

/// Where a realized spec lands
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    /// Remux into a new file
    NewFile { path: PathBuf },
    /// Apply the edits to the source file itself with mkvpropedit; only
    /// metadata edits qualify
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

/// Appended to the output path while a job is writing it
pub(super) const STAGING_SUFFIX: &str = ".remuxkit-tmp";

/// `out.mkv` is written as `out.mkv.remuxkit-tmp` until it is complete
pub(super) fn staging_path(output: &Path) -> PathBuf {
    let mut os = output.as_os_str().to_owned();
    os.push(STAGING_SUFFIX);
    PathBuf::from(os)
}

/// One kept track and the edits applied to it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackSelection {
    /// mkvmerge file id: 0 = the input, n = `extras[n-1]`
    #[serde(default)]
    pub source: usize,
    /// mkvmerge track id (file order; equals the ffprobe stream index)
    pub id: u64,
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

/// How everything outside the spec names a track
#[derive(
    Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct TrackRef {
    /// 0 = the input, n = `extras[n-1]`
    pub source: usize,
    pub id: u64,
}

impl TrackRef {
    /// Track `id` of the input
    pub const fn input(id: u64) -> TrackRef {
        TrackRef { source: 0, id }
    }

    /// The letter an extra's tracks carry: `A` for the first, `Z` the
    /// 26th, `AA` the 27th; the input's carry none
    pub fn source_label(source: usize) -> String {
        let mut label = Vec::new();
        let mut n = source;
        while n > 0 {
            n -= 1;
            label.push(b'A' + (n % 26) as u8);
            n /= 26;
        }
        label.reverse();

        String::from_utf8(label).expect("ASCII letters")
    }
}

/// `1` for the input's track 1, `B1` for the second extra's
impl std::fmt::Display for TrackRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", TrackRef::source_label(self.source), self.id)
    }
}

/// Not `3` or `A0`
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a track. Eg. id: `3` is the input's track 3, `A0` the first extra's track 0")]
pub struct InvalidTrackRef(pub String);

/// Parses what `Display` writes; `a0` reads as `A0`
impl std::str::FromStr for TrackRef {
    type Err = InvalidTrackRef;

    fn from_str(s: &str) -> Result<TrackRef, InvalidTrackRef> {
        let invalid = || InvalidTrackRef(s.to_owned());
        let digits = s.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let letters = &s[..s.len() - digits.len()];

        let id = digits.parse().map_err(|_| invalid())?;
        let source = letters.bytes().try_fold(0usize, |n, b| {
            let letter = usize::from(b.to_ascii_uppercase() - b'A') + 1;
            n.checked_mul(26)?.checked_add(letter)
        });

        Ok(TrackRef {
            source: source.ok_or_else(invalid)?,
            id,
        })
    }
}

/// Debug reads as Display: one token per track in snapshots and assertions
impl std::fmt::Debug for TrackRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// The per-track flags a selection can set, one mkvmerge option each
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TrackFlag {
    Default,
    Forced,
    HearingImpaired,
    VisualImpaired,
    Commentary,
    Original,
    TextDescriptions,
}

impl TrackFlag {
    pub const ALL: [TrackFlag; 7] = [
        TrackFlag::Default,
        TrackFlag::Forced,
        TrackFlag::HearingImpaired,
        TrackFlag::VisualImpaired,
        TrackFlag::Commentary,
        TrackFlag::Original,
        TrackFlag::TextDescriptions,
    ];

    pub fn mkvmerge_option(self) -> &'static str {
        match self {
            TrackFlag::Default => "--default-track-flag",
            TrackFlag::Forced => "--forced-display-flag",
            TrackFlag::HearingImpaired => "--hearing-impaired-flag",
            TrackFlag::VisualImpaired => "--visual-impaired-flag",
            TrackFlag::Commentary => "--commentary-flag",
            TrackFlag::Original => "--original-flag",
            TrackFlag::TextDescriptions => "--text-descriptions-flag",
        }
    }

    /// The flag as mkvpropedit's `--set` names it
    pub fn mkvpropedit_property(self) -> &'static str {
        match self {
            TrackFlag::Default => "flag-default",
            TrackFlag::Forced => "flag-forced",
            TrackFlag::HearingImpaired => "flag-hearing-impaired",
            TrackFlag::VisualImpaired => "flag-visual-impaired",
            TrackFlag::Commentary => "flag-commentary",
            TrackFlag::Original => "flag-original",
            TrackFlag::TextDescriptions => "flag-text-descriptions",
        }
    }

    /// The flag as the probe saw it on a track
    pub fn of(self, c: &TrackCommon) -> bool {
        match self {
            TrackFlag::Default => c.default,
            TrackFlag::Forced => c.forced,
            TrackFlag::HearingImpaired => c.hearing_impaired,
            TrackFlag::VisualImpaired => c.visual_impaired,
            TrackFlag::Commentary => c.commentary,
            TrackFlag::Original => c.original,
            TrackFlag::TextDescriptions => c.text_descriptions,
        }
    }
}

/// Short kebab-case names, as the CLI prints and accepts them
impl std::fmt::Display for TrackFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrackFlag::Default => "default",
            TrackFlag::Forced => "forced",
            TrackFlag::HearingImpaired => "sdh",
            TrackFlag::VisualImpaired => "visual-impaired",
            TrackFlag::Commentary => "commentary",
            TrackFlag::Original => "original",
            TrackFlag::TextDescriptions => "text-descriptions",
        })
    }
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

/// The mkvmerge track classes a selection can address
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
}

impl std::fmt::Display for TrackKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrackKind::Video => "video",
            TrackKind::Audio => "audio",
            TrackKind::Subtitle => "subtitle",
        })
    }
}

/// Tri-state edit for values where mkvmerge distinguishes "don't touch"
/// from "set" and "remove"
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Edit<T> {
    /// Keep whatever the source has
    #[default]
    Keep,
    Set(T),
    /// Remove the value from the output
    Clear,
}

/// One entry of the output's attachment set
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentSelection {
    /// An input attachment, by mkvmerge id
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

/// A stream written to a file of its own by mkvextract
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Extraction {
    Track {
        track: TrackRef,
        path: PathBuf,
    },
    /// An input attachment, by mkvmerge id
    Attachment {
        id: u64,
        path: PathBuf,
    },
}

/// What an extraction reads
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub enum ExtractRef {
    Track(TrackRef),
    Attachment(u64),
}

impl std::fmt::Display for ExtractRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExtractRef::Track(track) => write!(f, "track {track}"),
            ExtractRef::Attachment(id) => write!(f, "attachment {id}"),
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

    pub fn subject(&self) -> ExtractRef {
        match self {
            Extraction::Track { track, .. } => ExtractRef::Track(*track),
            Extraction::Attachment { id, .. } => ExtractRef::Attachment(*id),
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Extraction::Track { path, .. } | Extraction::Attachment { path, .. } => path,
        }
    }

    pub fn path_mut(&mut self) -> &mut PathBuf {
        match self {
            Extraction::Track { path, .. } | Extraction::Attachment { path, .. } => path,
        }
    }

    /// Every file the extraction writes, as `probes` name the track's
    /// codec: a VobSub track's `.idx` and `.sub` whatever extension its
    /// path carries, one file otherwise
    pub fn files(&self, probes: &[MediaInfo]) -> Vec<PathBuf> {
        match self {
            Extraction::Track { track, path } => {
                super::extract::files_written(path, super::extract::codec_id(probes, *track))
            }
            Extraction::Attachment { path, .. } => vec![path.clone()],
        }
    }

    /// Point the path at the file mkvextract writes first: VobSub's
    /// `.idx`, whatever extension the path was given
    pub fn normalise_path(&mut self, probes: &[MediaInfo]) {
        let mut files = self.files(probes);
        *self.path_mut() = files.swap_remove(0);
    }

    /// The mkvmerge file id the extraction reads
    pub fn source(&self) -> usize {
        match self {
            Extraction::Track { track, .. } => track.source,
            Extraction::Attachment { .. } => 0,
        }
    }
}

/// A problem with a [`RemuxSpec`]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, serde::Serialize)]
pub enum SpecError {
    #[error("track {track} does not exist in its source")]
    UnknownTrack { track: TrackRef },

    #[error("track {track} names a source the spec does not have")]
    UnknownSource { track: TrackRef },

    #[error("track {track} is not part of the selection")]
    NotSelected { track: TrackRef },

    #[error("track {track} is selected more than once")]
    DuplicateTrack { track: TrackRef },

    #[error(
        "track {track} was selected as {spec}, but the source has {probed}; \
         the file has changed since it was probed"
    )]
    KindMismatch {
        track: TrackRef,
        spec: TrackKind,
        probed: TrackKind,
    },

    #[error(
        "track {track} was selected with UID {spec}, but the source has UID {probed}; \
         the file has changed since it was probed"
    )]
    UidMismatch {
        track: TrackRef,
        spec: u64,
        probed: u64,
    },

    #[error("no tracks selected")]
    NoTracksSelected,

    #[error("attachment {id} does not exist in the input")]
    UnknownAttachment { id: u64 },

    #[error("attachment {id} is listed more than once")]
    DuplicateAttachment { id: u64 },

    #[error("`{}` is attached more than once", path.display())]
    DuplicateAttach { path: PathBuf },

    #[error("the output path is the input path")]
    OutputIsInput,

    #[error("the output path is an existing directory, not a file")]
    OutputIsDirectory,

    #[error("the output file already exists (set `overwrite` to replace it)")]
    OutputExists,

    #[error(
        "the input is the output's temporary staging path; the remux would overwrite its own input"
    )]
    InputIsStaging,

    #[error("in-place editing only works on Matroska files")]
    InPlaceNotMatroska,

    #[error("cannot edit in place: \"{change}\" needs a full remux")]
    InPlaceNeedsRemux { change: String },

    #[error("no changes to apply in place")]
    InPlaceNothingToDo,

    #[error("the spec changes the container, but its destination is untouched")]
    UntouchedWithEdits,

    #[error("nothing to do: the container is untouched and nothing is extracted")]
    UntouchedNothingToDo,

    #[error("{subject} is extracted more than once")]
    DuplicateExtraction { subject: ExtractRef },

    #[error("{subject} cannot be extracted: its source is not a Matroska file")]
    ExtractNotMatroska { subject: ExtractRef },

    #[error("track {track} cannot be extracted: mkvextract has no output format for {codec_id}")]
    ExtractUnsupported { track: TrackRef, codec_id: String },

    #[error("an extraction to `{}` collides with another path of the job", path.display())]
    ExtractPathClash { path: PathBuf },

    #[error("the extraction path `{}` is an existing directory, not a file", path.display())]
    ExtractIsDirectory { path: PathBuf },

    #[error("`{}` already exists (set `overwrite` to replace it)", path.display())]
    ExtractExists { path: PathBuf },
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
            title: Edit::Keep,
            tracks: info
                .tracks
                .iter()
                .filter_map(TrackSelection::keeping)
                .collect(),
            keep_chapters: true,
            attachments: info
                .attachments
                .iter()
                .map(|a| AttachmentSelection::Keep(a.id))
                .collect(),
            extracts: Vec::new(),
        }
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
            if let Extraction::Track { track, .. } = e {
                renumber(&mut track.source);
            }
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

    /// The file behind mkvmerge file id `source`
    pub fn source_path(&self, source: usize) -> Option<&Path> {
        match source {
            0 => Some(&self.input),
            n => self.extras.get(n - 1).map(PathBuf::as_path),
        }
    }

    /// Every file mkvmerge reads, in file id order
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

    /// Whether a kept track or an extraction reads mkvmerge file `source`
    fn reads(&self, source: usize) -> bool {
        self.tracks.iter().any(|t| t.source == source)
            || self.extracts.iter().any(|e| e.source() == source)
    }

    /// Check the spec against the probes of its sources (one per source,
    /// the input's first), collecting every problem rather than stopping
    /// at the first
    pub fn validate(&self, probes: &[MediaInfo]) -> Result<(), Vec<SpecError>> {
        let mut errors = Vec::new();

        if self.tracks.is_empty() {
            errors.push(SpecError::NoTracksSelected);
        }

        match &self.destination {
            Destination::InPlace => {
                errors.extend(super::changes::in_place_blockers(self, probes));
            }
            Destination::NewFile { path } => {
                if self.read_sources().any(|source| same_path(source, path)) {
                    errors.push(SpecError::OutputIsInput);
                } else if path.is_dir() {
                    errors.push(SpecError::OutputIsDirectory);
                } else if path.exists() {
                    let aliased = self
                        .read_sources()
                        .any(|source| same_file::is_same_file(source, path).unwrap_or(false));
                    if aliased {
                        errors.push(SpecError::OutputIsInput);
                    } else if !self.overwrite {
                        errors.push(SpecError::OutputExists);
                    }
                }

                let staging = staging_path(path);
                if self
                    .read_sources()
                    .any(|source| same_path(source, &staging))
                {
                    errors.push(SpecError::InputIsStaging);
                }
            }
            Destination::Untouched => {
                let changes = super::changes::changes(self, probes);
                if changes
                    .iter()
                    .any(super::changes::Change::touches_container)
                {
                    errors.push(SpecError::UntouchedWithEdits);
                } else if self.extracts.is_empty() {
                    errors.push(SpecError::UntouchedNothingToDo);
                }
            }
        }

        let known: HashMap<TrackRef, (TrackKind, Option<u64>, &TrackCommon)> = probes
            .iter()
            .enumerate()
            .flat_map(|(source, probe)| {
                probe.tracks.iter().filter_map(move |t| {
                    let (id, kind, uid) = selectable(t)?;
                    Some((TrackRef { source, id }, (kind, uid, t.common()?)))
                })
            })
            .collect();

        let mut seen = std::collections::HashSet::new();
        for t in &self.tracks {
            let track = t.track_ref();
            if !seen.insert(track) {
                errors.push(SpecError::DuplicateTrack { track });
                continue;
            }
            if self.source_path(t.source).is_none() {
                errors.push(SpecError::UnknownSource { track });
                continue;
            }

            match known.get(&track) {
                None => errors.push(SpecError::UnknownTrack { track }),
                Some((kind, ..)) if *kind != t.kind => errors.push(SpecError::KindMismatch {
                    track,
                    spec: t.kind,
                    probed: *kind,
                }),
                Some((_, probed_uid, _)) => {
                    if let (Some(spec), Some(probed)) = (t.uid, *probed_uid)
                        && spec != probed
                    {
                        errors.push(SpecError::UidMismatch {
                            track,
                            spec,
                            probed,
                        });
                    }
                }
            }
        }

        let mut kept = std::collections::HashSet::new();
        let mut attached: Vec<&PathBuf> = Vec::new();
        for a in &self.attachments {
            match a {
                AttachmentSelection::Keep(id) => {
                    if !kept.insert(*id) {
                        errors.push(SpecError::DuplicateAttachment { id: *id });
                    } else if !probes[0].attachments.iter().any(|p| p.id == *id) {
                        errors.push(SpecError::UnknownAttachment { id: *id });
                    }
                }
                AttachmentSelection::Attach { path, .. } => {
                    if attached.iter().any(|p| same_path(p, path)) {
                        errors.push(SpecError::DuplicateAttach { path: path.clone() });
                    } else {
                        attached.push(path);
                    }
                }
            }
        }

        let output = match &self.destination {
            Destination::NewFile { path } => Some(path.as_path()),
            Destination::InPlace | Destination::Untouched => None,
        };
        let mut extracted = std::collections::HashSet::new();
        let mut written: Vec<PathBuf> = Vec::new();
        for e in &self.extracts {
            let subject = e.subject();
            if !extracted.insert(subject) {
                errors.push(SpecError::DuplicateExtraction { subject });
                continue;
            }

            match subject {
                ExtractRef::Track(track) => match known.get(&track) {
                    None => errors.push(SpecError::UnknownTrack { track }),
                    Some(_) if !probes[track.source].container.is_matroska() => {
                        errors.push(SpecError::ExtractNotMatroska { subject });
                    }
                    Some((.., common)) => {
                        let selection = self.tracks.iter().find(|t| t.track_ref() == track);
                        let codec_id = super::extract::effective_codec_id(common, selection);
                        if codec_id.and_then(super::extract::extension).is_none() {
                            errors.push(SpecError::ExtractUnsupported {
                                track,
                                codec_id: codec_id.unwrap_or_default().to_owned(),
                            });
                        }
                    }
                },
                ExtractRef::Attachment(id) => {
                    if !probes[0].attachments.iter().any(|a| a.id == id) {
                        errors.push(SpecError::UnknownAttachment { id });
                    } else if !probes[0].container.is_matroska() {
                        errors.push(SpecError::ExtractNotMatroska { subject });
                    }
                }
            }

            // every file it writes, the twin included
            for path in e.files(probes) {
                // the job already writes or reads the path
                let clashes = written
                    .iter()
                    .map(PathBuf::as_path)
                    .chain(output)
                    .chain(self.read_sources())
                    .any(|p| same_path(p, &path));
                let aliased = || {
                    self.read_sources()
                        .any(|source| same_file::is_same_file(source, &path).unwrap_or(false))
                };

                if clashes || (path.exists() && aliased()) {
                    errors.push(SpecError::ExtractPathClash { path });
                } else if path.is_dir() {
                    errors.push(SpecError::ExtractIsDirectory { path });
                } else {
                    if path.exists() && !self.overwrite {
                        errors.push(SpecError::ExtractExists { path: path.clone() });
                    }
                    written.push(path);
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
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
                .and_then(|p| {
                    p.tracks
                        .iter()
                        .find(|t| selectable(t).is_some_and(|(id, ..)| id == self.id))
                })
                .and_then(Track::common)
                .is_some_and(|c| c.default)
        })
    }

    /// The identity selection for `track` of the input
    pub fn keeping(track: &Track) -> Option<TrackSelection> {
        TrackSelection::keeping_from(0, track)
    }

    /// The identity selection for `track` of mkvmerge file `source`
    pub fn keeping_from(source: usize, track: &Track) -> Option<TrackSelection> {
        let (id, kind, uid) = selectable(track)?;
        Some(TrackSelection {
            source,
            id,
            kind,
            uid,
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

    pub fn track_ref(&self) -> TrackRef {
        TrackRef {
            source: self.source,
            id: self.id,
        }
    }
}

/// The mkvmerge-selectable identity of a probed track.
pub(super) fn selectable(track: &Track) -> Option<(u64, TrackKind, Option<u64>)> {
    let kind = match track {
        Track::Video(_) => TrackKind::Video,
        Track::Audio(_) => TrackKind::Audio,
        Track::Subtitle(_) => TrackKind::Subtitle,
        Track::Other { .. } => return None,
    };

    let c = track.common()?;
    Some((u64::from(c.index), kind, c.uid))
}

/// Best-effort "same file" check without touching the filesystem
pub fn same_path(a: &Path, b: &Path) -> bool {
    let abs = |p: &Path| {
        // `absolute("")` is an error, though an empty parent means the
        // current folder
        let p = if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        };
        std::path::absolute(p).unwrap_or_else(|_| p.to_owned())
    };
    let (a, b) = (abs(a), abs(b));

    if cfg!(any(windows, target_os = "macos")) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

// `serde` doesn't support `#[serde(default = true)]` for bools, so we need a function
fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{attachment, info, subtitle, video};
    use std::slice::from_ref;

    fn audio(index: u32, uid: Option<u64>) -> Track {
        let mut track = crate::testing::audio(index);
        track.common_mut().unwrap().uid = uid;
        track
    }

    #[test]
    fn staging_path_is_a_sibling() {
        assert_eq!(
            staging_path(Path::new("a/out.mkv")),
            Path::new("a/out.mkv.remuxkit-tmp")
        );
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
        assert!(spec.keep_chapters);
        assert_eq!(spec.attachments, vec![AttachmentSelection::Keep(1)]);
        assert_eq!(spec.validate(from_ref(&info)), Ok(()));
    }

    #[test]
    fn attachment_selections_validate() {
        let mut info = info(vec![video(0)]);
        info.attachments.push(attachment(1));
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");

        spec.attachments.push(AttachmentSelection::Keep(1));
        spec.attachments.push(AttachmentSelection::Keep(9));
        spec.attachments.extend([
            AttachmentSelection::Attach {
                path: "cover.png".into(),
                name: None,
            },
            AttachmentSelection::Attach {
                path: "cover.png".into(),
                name: Some("cover_land.png".into()),
            },
        ]);

        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![
                SpecError::DuplicateAttachment { id: 1 },
                SpecError::UnknownAttachment { id: 9 },
                SpecError::DuplicateAttach {
                    path: "cover.png".into()
                },
            ])
        );
    }

    #[test]
    fn validate_rejects_unknown_duplicate_empty() {
        let info = info(vec![audio(0, None)]);

        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        spec.tracks.push(spec.tracks[0].clone());
        spec.tracks.push(TrackSelection {
            id: 9,
            ..spec.tracks[0].clone()
        });
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![
                SpecError::DuplicateTrack {
                    track: TrackRef::input(0)
                },
                SpecError::UnknownTrack {
                    track: TrackRef::input(9)
                },
            ])
        );

        let mut empty = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        empty.tracks.clear();
        assert_eq!(
            empty.validate(from_ref(&info)),
            Err(vec![SpecError::NoTracksSelected])
        );
    }

    #[test]
    fn validate_rejects_output_equals_input() {
        let info = info(vec![audio(0, None)]);
        let spec = RemuxSpec::keeping_all(&info, "movie.mkv", "movie.mkv");
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![SpecError::OutputIsInput])
        );

        // case-insensitive where the platform's filesystems are
        if cfg!(any(windows, target_os = "macos")) {
            let spec = RemuxSpec::keeping_all(&info, "Movie.MKV", "movie.mkv");
            assert_eq!(
                spec.validate(from_ref(&info)),
                Err(vec![SpecError::OutputIsInput])
            );
        }
    }

    #[test]
    fn validate_checks_what_exists_at_the_output() {
        let info = info(vec![audio(0, None)]);
        let dir = std::env::temp_dir().join("remuxkit-spec-output");
        std::fs::create_dir_all(&dir).unwrap();

        // a directory is never a valid output
        let spec = RemuxSpec::keeping_all(&info, "in.mkv", &dir);
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![SpecError::OutputIsDirectory])
        );

        // a not-yet-existing file is the normal case
        let fresh = dir.join("fresh.mkv");
        let _ = std::fs::remove_file(&fresh);
        let spec = RemuxSpec::keeping_all(&info, "in.mkv", &fresh);
        assert_eq!(spec.validate(from_ref(&info)), Ok(()));

        // an existing file is refused unless overwrite is set
        let existing = dir.join("existing.mkv");
        std::fs::write(&existing, b"precious").unwrap();
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", &existing);
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![SpecError::OutputExists])
        );
        spec.overwrite = true;
        assert_eq!(spec.validate(from_ref(&info)), Ok(()));
    }

    #[test]
    fn validate_sees_through_output_aliases_of_the_input() {
        let info = info(vec![audio(0, None)]);
        let dir = std::env::temp_dir().join("remuxkit-spec-alias");
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("input.mkv");
        std::fs::write(&input, b"source").unwrap();

        // a different spelling of the same file, via a `..` hop, that a
        // lexical comparison may not normalize away
        let alias = dir
            .join("..")
            .join(dir.file_name().unwrap())
            .join("input.mkv");
        assert_ne!(
            alias, input,
            "the spellings must differ for this to test anything"
        );

        let mut spec = RemuxSpec::keeping_all(&info, &input, &alias);
        spec.overwrite = true; // even an explicit overwrite must not clobber the input
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![SpecError::OutputIsInput])
        );
    }

    #[test]
    fn validate_rejects_input_at_staging_path() {
        let info = info(vec![audio(0, None)]);

        let spec = RemuxSpec::keeping_all(&info, "out.mkv.remuxkit-tmp", "out.mkv");
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![SpecError::InputIsStaging])
        );

        if cfg!(any(windows, target_os = "macos")) {
            let spec = RemuxSpec::keeping_all(&info, "OUT.MKV.REMUXKIT-TMP", "out.mkv");
            assert_eq!(
                spec.validate(from_ref(&info)),
                Err(vec![SpecError::InputIsStaging])
            );
        }

        // a same-named file elsewhere is fine
        let spec = RemuxSpec::keeping_all(&info, "elsewhere/out.mkv.remuxkit-tmp", "out.mkv");
        assert_eq!(spec.validate(from_ref(&info)), Ok(()));
    }

    #[test]
    fn validate_in_place_skips_output_checks() {
        let mut probe = info(vec![video(0), audio(1, Some(7))]);
        probe.container.format = Some("matroska,webm".to_owned());

        // output == input would be rejected for a staged job; in place it
        // is meaningless and ignored
        let mut spec = RemuxSpec::keeping_all(&probe, "movie.mkv", "movie.mkv");
        spec.destination = Destination::InPlace;
        spec.tracks[1].forced = Some(true);
        assert_eq!(spec.validate(from_ref(&probe)), Ok(()));
    }

    #[test]
    fn validate_in_place_needs_changes_mkvpropedit_can_apply() {
        let mut probe = info(vec![video(0), audio(1, Some(7))]);
        probe.container.format = Some("matroska,webm".to_owned());

        // nothing to change: an in-place no-op is refused
        let mut idle = RemuxSpec::keeping_all(&probe, "movie.mkv", "out.mkv");
        idle.destination = Destination::InPlace;
        assert_eq!(
            idle.validate(from_ref(&probe)),
            Err(vec![SpecError::InPlaceNothingToDo])
        );

        // dropping a track takes a full remux
        let mut dropping = RemuxSpec::keeping_all(&probe, "movie.mkv", "out.mkv");
        dropping.destination = Destination::InPlace;
        dropping.select_tracks(&[0].map(TrackRef::input)).unwrap();
        assert_eq!(
            dropping.validate(from_ref(&probe)),
            Err(vec![SpecError::InPlaceNeedsRemux {
                change: "drop audio #1".to_owned()
            }])
        );

        // a metadata edit alongside keeps the remux-only blocker
        let mut mixed = RemuxSpec::keeping_all(&probe, "movie.mkv", "out.mkv");
        mixed.destination = Destination::InPlace;
        mixed.select_tracks(&[1, 0].map(TrackRef::input)).unwrap();
        mixed.tracks[0].forced = Some(true);
        assert_eq!(
            mixed.validate(from_ref(&probe)),
            Err(vec![SpecError::InPlaceNeedsRemux {
                change: "reorder tracks".to_owned()
            }])
        );
    }

    #[test]
    fn validate_in_place_requires_matroska() {
        let mut mp4 = info(vec![video(0), audio(1, None)]);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());

        let mut spec = RemuxSpec::keeping_all(&mp4, "movie.mp4", "out.mkv");
        spec.destination = Destination::InPlace;
        spec.tracks[1].forced = Some(true);
        assert_eq!(
            spec.validate(from_ref(&mp4)),
            Err(vec![SpecError::InPlaceNotMatroska])
        );
    }

    #[test]
    fn validate_detects_staleness() {
        let info = info(vec![video(0), audio(1, Some(7))]);
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");

        // the file changed: the probed UID no longer matches the spec's
        spec.tracks[1].uid = Some(8);
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![SpecError::UidMismatch {
                track: TrackRef::input(1),
                spec: 8,
                probed: 7,
            }])
        );

        // ...or the track at this id is now a different kind entirely
        spec.tracks[1].uid = Some(7);
        spec.tracks[1].kind = TrackKind::Subtitle;
        assert_eq!(
            spec.validate(from_ref(&info)),
            Err(vec![SpecError::KindMismatch {
                track: TrackRef::input(1),
                spec: TrackKind::Subtitle,
                probed: TrackKind::Audio,
            }])
        );

        // a selection without a UID (non-Matroska source) is not stale
        spec.tracks[1].kind = TrackKind::Audio;
        spec.tracks[1].uid = None;
        assert_eq!(spec.validate(from_ref(&info)), Ok(()));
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
        spec.extracts.push(Extraction::track(
            TrackRef { source: 1, id: 1 },
            "extra.ac3",
        ));
        spec.extracts.push(Extraction::attachment(2, "cover.png"));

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
        assert!(spec.keep_chapters);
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

    #[test]
    fn track_ref_reads_as_the_cli_writes_it() {
        assert_eq!(TrackRef::input(3), TrackRef { source: 0, id: 3 });
        assert_eq!(TrackRef::input(3).to_string(), "3");
        assert_eq!(TrackRef { source: 2, id: 1 }.to_string(), "B1");
        assert_eq!(TrackRef { source: 27, id: 0 }.to_string(), "AA0");
        for text in ["3", "B1", "Z4", "AA0"] {
            assert_eq!(text.parse::<TrackRef>().unwrap().to_string(), text);
        }
        assert_eq!(
            "a0".parse(),
            Ok(TrackRef { source: 1, id: 0 }),
            "either case"
        );
        for bad in ["", "A", "0A", "1:0", "x"] {
            assert!(bad.parse::<TrackRef>().is_err(), "{bad}");
        }
        // source order: every input track before any extra's
        assert!(TrackRef::input(5) < TrackRef { source: 1, id: 0 });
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
    fn tracks_are_addressed_per_source() {
        let (probes, spec) = with_extra();
        assert_eq!(spec.validate(&probes), Ok(()), "1 and 1:1 differ");
        assert_eq!(
            spec.sources().collect::<Vec<_>>(),
            [Path::new("in.mkv"), Path::new("extra.mkv")]
        );
        assert_eq!(spec.source_path(1), Some(Path::new("extra.mkv")));
        assert_eq!(spec.source_path(2), None);
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs,
            [
                TrackRef::input(0),
                TrackRef::input(1),
                TrackRef { source: 1, id: 0 },
                TrackRef { source: 1, id: 1 },
            ]
        );

        // the extra changed since probing, a track it does not have, and
        // a file the spec does not list
        let mut broken = spec.clone();
        broken.tracks[2].uid = Some(8);
        broken.tracks[3].id = 5;
        broken.tracks.push(TrackSelection {
            source: 2,
            ..spec.tracks[3].clone()
        });
        assert_eq!(
            broken.validate(&probes),
            Err(vec![
                SpecError::UidMismatch {
                    track: TrackRef { source: 1, id: 0 },
                    spec: 8,
                    probed: 9,
                },
                SpecError::UnknownTrack {
                    track: TrackRef { source: 1, id: 5 }
                },
                SpecError::UnknownSource {
                    track: TrackRef { source: 2, id: 1 }
                },
            ])
        );

        // the output may not be any of the sources
        let mut clobbering = spec.clone();
        clobbering.destination = Destination::new_file("extra.mkv");
        assert_eq!(
            clobbering.validate(&probes),
            Err(vec![SpecError::OutputIsInput])
        );
    }

    #[test]
    fn an_unreferenced_extra_does_not_block_its_own_path() {
        // nothing borrows from the extra any more: `prune_extras` would
        // shed it at run, so its path is a fine output
        let (probes, mut spec) = with_extra();
        spec.tracks.retain(|t| t.source == 0);
        spec.destination = Destination::new_file("extra.mkv");
        assert_eq!(spec.validate(&probes), Ok(()));

        // still borrowed, still blocked
        let (probes, mut spec) = with_extra();
        spec.destination = Destination::new_file("extra.mkv");
        assert_eq!(spec.validate(&probes), Err(vec![SpecError::OutputIsInput]));
    }

    #[test]
    fn selection_edits_reach_across_sources() {
        let (_, mut spec) = with_extra();
        let borrowed = TrackRef { source: 1, id: 0 };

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

        spec.tracks.retain(|t| t.source != 1);
        spec.prune_extras();
        assert_eq!(spec.extras, [PathBuf::from("b.srt")]);
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs,
            [TrackRef::input(0), TrackRef { source: 1, id: 0 }],
            "the survivor is renumbered"
        );

        spec.tracks.retain(|t| t.source == 0);
        spec.prune_extras();
        assert_eq!(spec.extras, [] as [PathBuf; 0]);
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
            [
                TrackRef::input(0),
                TrackRef { source: 1, id: 0 },
                TrackRef { source: 1, id: 1 }
            ]
        );

        let subs = info(vec![subtitle(0)]);
        assert_eq!(spec.add_extra("subs.srt".into(), &subs), Some(2));
        assert_eq!(
            spec.add_extra("empty.mkv".into(), &info(vec![])),
            None,
            "nothing to borrow"
        );
        assert_eq!(spec.extras.len(), 2, "and not registered");
        assert_eq!(spec.validate(&[input, extra, subs]), Ok(()));
    }

    fn coded(mut track: Track, codec_id: &str) -> Track {
        track.common_mut().unwrap().codec_id = Some(codec_id.to_owned());
        track
    }

    /// A Matroska input: HEVC video 0, AC-3 audio 1, SRT subtitle 2
    fn matroska() -> MediaInfo {
        let mut probe = info(vec![
            coded(video(0), "V_MPEGH/ISO/HEVC"),
            coded(audio(1, Some(7)), "A_AC3"),
            coded(subtitle(2), "S_TEXT/UTF8"),
        ]);
        probe.container.format = Some("matroska,webm".to_owned());
        probe
    }

    #[test]
    fn untouched_only_extracts() {
        let probe = matroska();
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), "in.ac3"));
        assert_eq!(spec.validate(from_ref(&probe)), Ok(()));
        assert!(!spec.destination.writes_container());
        assert_eq!(spec.target(), Path::new("in.mkv"));

        // an edit has nowhere to go
        spec.tracks[2].forced = Some(true);
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![SpecError::UntouchedWithEdits])
        );

        // and without extractions there is no job
        spec.tracks[2].forced = None;
        spec.extracts.clear();
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![SpecError::UntouchedNothingToDo])
        );
    }

    #[test]
    fn extractions_name_probed_matroska_tracks_with_a_format() {
        let mut probe = matroska();
        probe.tracks.push(coded(subtitle(3), "S_DVBSUB"));
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "in.ac3"),
            Extraction::track(TrackRef::input(1), "again.ac3"),
            Extraction::track(TrackRef::input(9), "nine.bin"),
            Extraction::track(TrackRef::input(3), "in.dvb"),
        ];
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![
                SpecError::DuplicateExtraction {
                    subject: ExtractRef::Track(TrackRef::input(1))
                },
                SpecError::UnknownTrack {
                    track: TrackRef::input(9)
                },
                SpecError::ExtractUnsupported {
                    track: TrackRef::input(3),
                    codec_id: "S_DVBSUB".to_owned(),
                },
            ])
        );

        // a track the container leaves out is still extracted
        let mut excluded = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        excluded.select_tracks(&[0].map(TrackRef::input)).unwrap();
        excluded
            .extracts
            .push(Extraction::track(TrackRef::input(1), "in.ac3"));
        assert_eq!(excluded.validate(from_ref(&probe)), Ok(()));

        // mkvextract reads Matroska only
        let mp4 = info(vec![video(0), audio(1, None)]);
        let mut spec = RemuxSpec::keeping_all_to(&mp4, "in.mp4", Destination::Untouched);
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), "in.aac"));
        assert_eq!(
            spec.validate(from_ref(&mp4)),
            Err(vec![SpecError::ExtractNotMatroska {
                subject: ExtractRef::Track(TrackRef::input(1))
            }])
        );
    }

    #[test]
    fn attachment_extractions_name_the_inputs_attachments() {
        let mut probe = matroska();
        probe.attachments.push(attachment(1));
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.extracts = vec![
            Extraction::attachment(1, "cover.jpg"),
            Extraction::attachment(1, "again.jpg"),
            Extraction::attachment(9, "nine.bin"),
        ];
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![
                SpecError::DuplicateExtraction {
                    subject: ExtractRef::Attachment(1)
                },
                SpecError::UnknownAttachment { id: 9 },
            ])
        );

        spec.extracts.truncate(1);
        assert_eq!(spec.validate(from_ref(&probe)), Ok(()));
        assert_eq!(spec.extracts[0].source(), 0);

        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![SpecError::ExtractNotMatroska {
                subject: ExtractRef::Attachment(1)
            }])
        );
    }

    #[test]
    fn extraction_paths_are_the_jobs_alone() {
        let probe = matroska();
        let base = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");

        // the output and a source are taken
        let mut spec = base.clone();
        spec.extracts = vec![
            Extraction::track(TrackRef::input(0), "out.mkv"),
            Extraction::track(TrackRef::input(1), "in.mkv"),
        ];
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![
                SpecError::ExtractPathClash {
                    path: "out.mkv".into()
                },
                SpecError::ExtractPathClash {
                    path: "in.mkv".into()
                },
            ])
        );

        // of two extractions to one file, the second is at fault
        let mut spec = base.clone();
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "x.ac3"),
            Extraction::track(TrackRef::input(2), "x.ac3"),
        ];
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![SpecError::ExtractPathClash {
                path: "x.ac3".into()
            }])
        );

        // VobSub's twin is a path of the job too, whatever the path's
        // extension; another codec's `.idx` has none
        let mut vobsub = probe.clone();
        vobsub.tracks.push(coded(subtitle(3), "S_VOBSUB"));
        let mut spec = base.clone();
        spec.extracts = vec![
            Extraction::track(TrackRef::input(3), "x.bin"),
            Extraction::track(TrackRef::input(2), "x.sub"),
        ];
        assert_eq!(
            spec.extracts[0].files(from_ref(&vobsub)),
            [PathBuf::from("x.idx"), PathBuf::from("x.sub")]
        );
        assert_eq!(
            spec.validate(from_ref(&vobsub)),
            Err(vec![SpecError::ExtractPathClash {
                path: "x.sub".into()
            }])
        );
        spec.extracts[0].normalise_path(from_ref(&vobsub));
        assert_eq!(spec.extracts[0].path(), Path::new("x.idx"));
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "x.idx"),
            Extraction::track(TrackRef::input(2), "x.sub"),
        ];
        assert_eq!(spec.validate(from_ref(&vobsub)), Ok(()));

        // what exists at the path is precious unless overwrite says otherwise
        let dir = std::env::temp_dir().join("remuxkit-spec-extract");
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("existing.ac3");
        std::fs::write(&existing, b"precious").unwrap();
        let mut spec = base.clone();
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), &existing));
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![SpecError::ExtractExists {
                path: existing.clone()
            }])
        );
        spec.overwrite = true;
        assert_eq!(spec.validate(from_ref(&probe)), Ok(()));

        // a directory is never a file to write, consent or not
        spec.extracts = vec![Extraction::track(TrackRef::input(1), &dir)];
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![SpecError::ExtractIsDirectory { path: dir.clone() }])
        );

        // a twin that exists is as precious as the file itself
        let twin = dir.join("subs.sub");
        std::fs::write(&twin, b"precious").unwrap();
        let mut spec = base.clone();
        spec.extracts
            .push(Extraction::track(TrackRef::input(3), dir.join("subs.idx")));
        assert_eq!(
            spec.validate(from_ref(&vobsub)),
            Err(vec![SpecError::ExtractExists { path: twin.clone() }])
        );
        let _ = std::fs::remove_file(twin);
    }

    #[test]
    fn an_empty_folder_is_the_current_one() {
        assert!(same_path(Path::new(""), Path::new(".")));
        assert!(same_path(Path::new("a.srt"), Path::new("./a.srt")));
        assert!(!same_path(Path::new("a.srt"), Path::new("b/a.srt")));
    }

    #[test]
    fn extract_only_on_a_new_file_still_copies() {
        let probe = matroska();
        let dir = std::env::temp_dir().join("remuxkit-spec-extract");
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("existing.mkv");
        std::fs::write(&existing, b"precious").unwrap();

        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", &existing);
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), "in.ac3"));
        assert_eq!(
            spec.validate(from_ref(&probe)),
            Err(vec![SpecError::OutputExists])
        );
    }

    #[test]
    fn an_extraction_keeps_its_extra() {
        let input = info(vec![video(0)]);
        let extra = matroska();
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("extra.mkv".into(), &extra), Some(1));
        assert_eq!(spec.add_extra("more.mkv".into(), &extra), Some(2));
        spec.extracts.push(Extraction::track(
            TrackRef { source: 1, id: 1 },
            "extra.ac3",
        ));
        spec.tracks.retain(|t| t.source != 1);

        // mkvextract reads the extra: its path is no output
        assert_eq!(spec.read_sources().count(), 3);
        let mut clobbering = spec.clone();
        clobbering.destination = Destination::new_file("extra.mkv");
        assert_eq!(
            clobbering.validate(&[input.clone(), extra.clone(), extra.clone()]),
            Err(vec![SpecError::OutputIsInput])
        );

        spec.prune_extras();
        assert_eq!(
            spec.extras,
            [PathBuf::from("extra.mkv"), PathBuf::from("more.mkv")]
        );

        // once the extraction goes, the extra goes and the next moves up
        spec.extracts = vec![Extraction::track(TrackRef { source: 2, id: 1 }, "more.ac3")];
        spec.prune_extras();
        assert_eq!(spec.extras, [PathBuf::from("more.mkv")]);
        assert_eq!(
            spec.extracts,
            [Extraction::track(TrackRef { source: 1, id: 1 }, "more.ac3")]
        );
        assert_eq!(spec.validate(&[input, extra]), Ok(()));
    }
}
