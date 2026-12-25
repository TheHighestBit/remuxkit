use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use remuxkit_core::changes::{Change, changes};
use remuxkit_core::encoder_parameters::{SavedSet, SavedSets};
use remuxkit_core::error::{AvError, Error};
use remuxkit_core::job::JobCanceller;
use remuxkit_core::job::JobReport;
use remuxkit_core::ops::{TriedParameters, TriedTrack};
use remuxkit_core::plan::{JobSteps, Plan, PlanContext, plan};
use remuxkit_core::probe::{MediaInfo, Track, TrackKind};
use remuxkit_core::spec::{
    Destination, DolbyVision, EncoderParameters, EncoderSettings, ExtractRef, Intents, PictureCrop,
    RemuxSpec, SpecError, TrackRef, TrackSelection, VideoCodec, VideoEncode, VideoEncoder,
    same_path, wants_webm,
};
use remuxkit_core::tools::Tools;

use crate::bulk::{self, Question};
use crate::workbench::goal::{self, Asked};

/// The containers of video that a reader of the muxer takes. A folder
/// dropped on the window opens its files of these
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "mov", "webm", "ts", "m2ts", "mts", "avi", "flv",
];

/// What the attachments `+` dialog offers: cover art and the fonts
/// subtitles use
pub const ATTACHMENT_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "ttf", "otf", "ttc"];

/// The two kinds of chapter file: chapter XML, and a text of a time line
/// and a name line for each chapter
pub const CHAPTER_FILE_EXTENSIONS: &[&str] = &["xml", "txt"];

pub fn is_video(path: &Path) -> bool {
    has_extension(path, VIDEO_EXTENSIONS)
}

fn has_extension(path: &Path, any_of: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| any_of.iter().any(|v| v.eq_ignore_ascii_case(e)))
}

/// Bare streams of the class that a reader of the muxer takes
fn streams(kind: TrackKind) -> &'static [&'static str] {
    match kind {
        TrackKind::Video => &[
            "h264", "264", "avc", "h265", "265", "hevc", "av1", "ivf", "m2v", "mpg", "mpeg",
        ],
        TrackKind::Audio => &[
            "ac3", "eac3", "ec3", "dts", "thd", "truehd", "mlp", "aac", "flac", "opus", "ogg",
            "mp3", "mp2", "wav", "m4a", "mka",
        ],
        TrackKind::Subtitle => &["srt", "ass", "ssa", "sup", "idx", "mks"],
    }
}

/// What the `+` dialog offers for extra selection
pub fn extensions(kind: TrackKind) -> Vec<&'static str> {
    streams(kind)
        .iter()
        .chain(VIDEO_EXTENSIONS)
        .copied()
        .collect()
}

/// The kinds of file the save dialog of an extraction offers, by their
/// extensions, where the extraction goes to `current`. The kind of
/// `current` is the first. Chapters go to either kind of chapter file, and
/// any other extraction to the one kind its path names
pub fn extensions_to_save_as(subject: ExtractRef, current: &Path) -> Vec<String> {
    let of_subject: &[&str] = match subject {
        ExtractRef::Chapters => CHAPTER_FILE_EXTENSIONS,
        _ => &[],
    };
    let own = current.extension().and_then(|own| own.to_str());
    let mut offered: Vec<String> = own.into_iter().map(str::to_owned).collect();
    for kind in of_subject {
        if !offered.iter().any(|own| own.eq_ignore_ascii_case(kind)) {
            offered.push((*kind).to_owned());
        }
    }

    offered
}

/// What the add-files dialog offers: any of it opens as a job, a bare
/// stream being the container-to-be
pub fn media_extensions() -> Vec<&'static str> {
    VIDEO_EXTENSIONS
        .iter()
        .chain(streams(TrackKind::Video))
        .chain(streams(TrackKind::Audio))
        .chain(streams(TrackKind::Subtitle))
        .copied()
        .collect()
}

/// The files directly in `folder` that a section's `+` adds from it: the
/// bare streams of `kind`, or the videos where it has none. `input`, the
/// file that they are added to, is not one of them
pub fn tracks_in(folder: &Path, kind: TrackKind, input: &Path) -> Vec<PathBuf> {
    let held = files_in(folder, &extensions(kind));
    let (bare, mut others): (Vec<_>, Vec<_>) = held
        .into_iter()
        .filter(|path| !same_path(path, input))
        .partition(|path| has_extension(path, streams(kind)));
    if !bare.is_empty() {
        others = bare;
    }

    others
}

/// The cover art and the fonts directly in `folder`
pub fn attachments_in(folder: &Path) -> Vec<PathBuf> {
    files_in(folder, ATTACHMENT_EXTENSIONS)
}

/// The files directly in `folder` with one of `extensions`, sorted. A name
/// that starts with a dot is hidden. macOS makes such a file beside each one
/// on a drive that is not its own
fn files_in(folder: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    let hidden = |path: &Path| {
        let name = path.file_name().unwrap_or_default();
        name.as_encoded_bytes().starts_with(b".")
    };
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut files: Vec<PathBuf> = entries
        .map(|entry| entry.path())
        .filter(|path| has_extension(path, extensions) && !hidden(path) && path.is_file())
        .collect();
    files.sort();

    files
}

/// `picked` with what `held` finds in each folder in the folder's place. A
/// file is there once
pub fn in_place_of_folders(
    picked: Vec<PathBuf>,
    held: impl Fn(&Path) -> Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    for path in picked {
        let of_path = match path.is_dir() {
            true => held(&path),
            false => vec![path],
        };
        for file in of_path {
            if !files.iter().any(|of| same_path(of, &file)) {
                files.push(file);
            }
        }
    }

    files
}

/// Walk `dirs` depth-first in sorted order, handing each directory's video
/// files (sorted) to `emit` as they are found. Containers only.
pub fn find_videos(
    dirs: &[PathBuf],
    mut emit: impl FnMut(Vec<PathBuf>) -> bool,
    cancelled: impl Fn() -> bool,
) {
    // a stack: the last pushed is visited next, so push in reverse
    let mut pending: Vec<PathBuf> = dirs.iter().rev().cloned().collect();

    while let Some(dir) = pending.pop() {
        if cancelled() {
            return;
        }

        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };

        let mut files = Vec::new();
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => subdirs.push(path),
                Ok(t) if t.is_file() && is_video(&path) => files.push(path),
                // a symlink to a file counts; a symlink to a directory does not
                Ok(t) if t.is_symlink() && is_video(&path) && path.is_file() => files.push(path),
                _ => {}
            }
        }

        subdirs.sort();
        pending.extend(subdirs.into_iter().rev());

        if !files.is_empty() {
            files.sort();

            if !emit(files) {
                return;
            }
        }
    }
}

/// Stable identity of an open file
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId(u64);

#[derive(Debug)]
pub struct FileEntry {
    pub id: FileId,
    pub path: PathBuf,
    pub probe: Probe,
    /// The latest job for this file. A new run replaces it. The first edit
    /// after it ended takes it away
    pub job: Option<JobState>,
    /// Files picked for a section that are not among the sources: probing,
    /// or failed and waiting to be dismissed. Just a temporary type until
    /// the probe succeeds and the file becomes a source.
    pub picks: Vec<Pick>,
    /// The crop detections of the file's video tracks that have yet to give
    /// a crop, or that ended without one
    pub crop_detections: HashMap<TrackRef, CropDetection>,
    /// The trial of the parameters of the file's encodes that a line
    /// gives. `None` while no encode has a line to try, while the plan has
    /// an error, and while the file has a job
    pub line_trial: Option<LineTrial>,
    /// How many trials the file has had. A trial's turn is its number
    pub line_trial_turns: u64,
}

/// A trial of the parameters of a file's encodes that a line gives. The
/// real encoder opens with each line
#[derive(Debug)]
pub struct LineTrial {
    /// What the trial tries. The trial stands for the file's edits while
    /// they give these
    pub tries: TriedParameters,
    /// The trial's number among the file's. A timer or a result that names
    /// another turn belongs to a trial that was replaced
    pub turn: u64,
    pub state: LineTrialState,
}

#[derive(Debug)]
pub enum LineTrialState {
    /// The edits changed a moment ago. The trial starts once they have
    /// been still
    Waiting,
    /// The trial runs. Dropping the handle stops it
    Running {
        _stops_when_dropped: iced::task::Handle,
    },
    /// Another file that is edited together with this one tries the same
    /// lines, and its result is taken
    Awaited,
    /// What each encoder made of its line
    Done(Vec<TriedTrack>),
    /// The trial did not run to its end. It says nothing of the lines, and
    /// holds no job. The job tries them itself before its first step
    Failed(Arc<Error>),
}

/// How a line of parameters stands with a job, as its field shows it
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineStanding {
    /// Nothing is said of the line as it stands. A trial that waits for
    /// the edits to be still has tried nothing yet
    Quiet,
    /// The encoder is open with the line as it stands
    Trying,
    /// The encoder took the line, and these are said of it. Each is a
    /// sentence that names who says it
    Noted(Vec<String>),
    /// The line's text keeps a job from running, for these reasons. It
    /// does not read, or the encoder's table has something against it
    Refused(Vec<String>),
    /// The encoder refused the line in its trial. The sentence is the
    /// error of a job that runs with the line: who refused, and why
    RefusedByEncoder(String),
}

impl LineTrial {
    /// Whether the trial has yet to end
    pub fn is_trying(&self) -> bool {
        matches!(
            self.state,
            LineTrialState::Waiting | LineTrialState::Running { .. } | LineTrialState::Awaited
        )
    }

    /// Why a job of these edits cannot run: the refusal of each line its
    /// encoder refused, as a job's error words it. Empty for every other
    /// trial
    pub fn refusals(&self) -> Vec<String> {
        match &self.state {
            LineTrialState::Done(tried) => (tried.iter())
                .filter_map(TriedTrack::refusal)
                .map(|refusal| refusal.to_string())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// How the trial leaves the line of `track`. The encoder's notes are
    /// worded as `TriedTrack::notes` words them. A trial that did not run
    /// to its end gives its error as a note
    pub fn at_line(&self, track: TrackRef) -> LineStanding {
        let tried = match &self.state {
            LineTrialState::Waiting | LineTrialState::Awaited => return LineStanding::Quiet,
            LineTrialState::Running { .. } => return LineStanding::Trying,
            LineTrialState::Failed(error) => return LineStanding::Noted(vec![error.to_string()]),
            LineTrialState::Done(tried) => tried.iter().find(|tried| tried.track == track),
        };

        let Some(tried) = tried else {
            return LineStanding::Quiet;
        };
        if let Some(refusal) = tried.refusal() {
            return LineStanding::RefusedByEncoder(refusal.to_string());
        }

        match tried.notes() {
            notes if notes.is_empty() => LineStanding::Quiet,
            notes => LineStanding::Noted(notes),
        }
    }
}

/// A crop detection of a video track, until one finds a crop. A found
/// crop goes into the track's encode, and the detection is forgotten
#[derive(Debug)]
pub enum CropDetection {
    Running,
    /// The picture has no black bars
    NoBars,
    Failed(Arc<Error>),
}

impl CropDetection {
    pub fn is_running(&self) -> bool {
        matches!(self, CropDetection::Running)
    }

    /// Why the detection failed. The crop section names the track above it,
    /// so the text leaves the file out
    pub fn failure(&self) -> Option<String> {
        match self {
            CropDetection::Failed(error) => Some(match error.as_ref() {
                Error::CropDetection { reason, .. } => reason.clone(),
                other => describe(other),
            }),
            _ => None,
        }
    }
}

/// A file picked for a section, until its probe makes it a source
#[derive(Debug)]
pub struct Pick {
    pub kind: TrackKind,
    pub path: PathBuf,
    /// Why it is not a source; picking the file again retries it
    pub failure: Option<PickFailure>,
}

#[derive(Debug)]
pub enum PickFailure {
    Probe(Arc<Error>),
    /// Probed fine, but has no track of the section's class
    NoTracks,
    /// The file the picks are for
    IsInput,
}

impl PickFailure {
    /// What the strip says after the file name
    pub fn reason(&self, kind: TrackKind, path: &Path) -> String {
        match self {
            PickFailure::NoTracks => format!("no {kind} tracks"),
            PickFailure::IsInput => "the open file itself".to_owned(),
            PickFailure::Probe(error) => match error.as_ref() {
                // ffprobe cannot tell a foreign format from a damaged file;
                // an extension the dialog does not offer can
                Error::Probe { source, .. }
                    if source.code() == Some(AvError::InvalidData)
                        && !has_extension(path, &extensions(kind)) =>
                {
                    match kind {
                        TrackKind::Video => "not a video file".to_owned(),
                        TrackKind::Audio => "not an audio or video file".to_owned(),
                        TrackKind::Subtitle => "not a subtitle or video file".to_owned(),
                    }
                }
                Error::Probe { source, .. } => describe(source),
                other => describe(other),
            },
        }
    }
}

/// A single run of a job. Used for the final report.
#[derive(Debug)]
pub struct Run {
    /// The spec as it was when the run started
    pub spec: RemuxSpec,
    pub warnings: Vec<String>,
    /// The plan's steps as compiled, and how far the job got in them
    pub steps: JobSteps,
}

#[derive(Debug)]
pub enum JobState {
    /// Waiting for the job slot, with the tools as they were when the job
    /// was queued. A job keeps the `Decode on` and `Encode on` picks of
    /// that moment
    Queued(Tools),
    Running {
        run: Run,
        started: Instant,
        /// `None` until the driver hands one back
        canceller: Option<JobCanceller>,
        /// Cancel was pressed; the driver is stopping
        cancelling: bool,
    },
    Done {
        run: Run,
        report: Arc<JobReport>,
        /// Start to report
        took: Duration,
    },
    Failed {
        run: Run,
        error: Arc<Error>,
        took: Duration,
        /// The file as it was edited, once a failed edit in place has had
        /// it read again. The file's new session has no edits
        lost: Option<Box<Session>>,
    },
}

#[derive(Debug)]
pub enum Probe {
    /// Behind the concurrency limit
    Waiting,
    Pending,
    // boxed to keep the probe-less variants small
    Ready(Box<Session>),
    Failed(Arc<Error>),
}

impl Probe {
    /// Starts as the identity remux: everything kept, nothing changed
    pub fn ready(info: MediaInfo, input: &Path) -> Probe {
        Probe::Ready(Box::new(Session::new(info, input)))
    }
}

/// A probed file's sources and edits with the plan they produce. Every
/// change goes through [`Session::edit`], so the plan is never stale
#[derive(Debug)]
pub struct Session {
    context: PlanContext,
    edits: Edits,
    plan: Plan,
    /// Another number after each edit, which no other edit has
    revision: u64,
}

/// How a file was before an edit of many files
#[derive(Debug)]
pub struct Snapshot {
    edits: Edits,
    /// `None` for an edit that leaves the sources and the picked files
    context: Option<PlanContext>,
    revision: u64,
}

impl Snapshot {
    /// What [`Session::revision`] was
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// A number that no edit had before
fn next_revision() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);

    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

impl Session {
    pub fn new(info: MediaInfo, input: &Path) -> Session {
        let spec = RemuxSpec::keeping_all(&info, input, default_output(input));
        let context = PlanContext {
            sources: vec![info],
            ..PlanContext::default()
        };
        Session {
            plan: plan(&spec, &context),
            context,
            edits: Edits::new(spec),
            revision: next_revision(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// How the file is now. `sources` adds the sources and the picked files,
    /// for an edit that can take them away
    pub fn snapshot(&self, sources: bool) -> Snapshot {
        Snapshot {
            edits: self.edits.clone(),
            context: sources.then(|| self.context.clone()),
            revision: self.revision,
        }
    }

    /// Whether the edit since `before` changed the file. One that did not
    /// is no edit, and the file has its revision from before again
    pub fn changed_since(&mut self, before: &Snapshot) -> bool {
        let Snapshot {
            edits,
            context,
            revision,
        } = before;
        let had_sources = context.as_ref().map(|context| context.sources.len());
        let has_sources = had_sources.is_none_or(|had| had == self.context.sources.len());
        if has_sources && *edits == self.edits {
            self.revision = *revision;
        }

        self.revision != *revision
    }

    pub fn context(&self) -> &PlanContext {
        &self.context
    }

    pub fn edits(&self) -> &Edits {
        &self.edits
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Whether the edits of `self` can be made on `other`, the same file
    /// read again. They name its tracks, attachments and chapters by their
    /// place, so these have to be the ones they were
    fn fits(&self, other: &Session) -> bool {
        let (was, is) = (&self.context.sources[0], &other.context.sources[0]);
        let place = |track: &Track| {
            let common = track.common();

            common.map(|track| (track.index, track.codec.clone(), track.uid, track.number))
        };
        let tracks = |info: &MediaInfo| -> Vec<_> { info.tracks.iter().map(place).collect() };
        let attachments = |info: &MediaInfo| -> Vec<_> {
            let attachments = info.attachments.iter();

            attachments
                .map(|file| (file.id, file.filename.clone(), file.size, file.uid))
                .collect()
        };

        tracks(was) == tracks(is)
            && attachments(was) == attachments(is)
            && was.chapters == is.chapters
    }

    /// Change the sources, the files or the edits, then replan
    pub fn edit<R>(&mut self, edit: impl FnOnce(&mut PlanContext, &mut Edits) -> R) -> R {
        let result = edit(&mut self.context, &mut self.edits);
        self.revision = next_revision();
        self.refresh();
        result
    }

    /// Names the saved sets among `sets` that the lines of the encodes
    /// are (`Edits::name_saved_sets`), and replans when a name changed
    pub fn name_saved_sets(&mut self, sets: &SavedSets) {
        if self.edits.name_saved_sets(sets) {
            self.refresh();
        }
    }

    /// Has the file edited in place, or written anew, as the files that it is
    /// edited with allow. It is no edit, so the last one can still be taken
    /// back
    pub fn go_in_place(&mut self, set: bool) {
        if self.edits.spec.in_place() != set {
            self.edits.set_in_place(set);
            self.refresh();
        }
    }

    /// Recompute the plan; after a job its validation is stale, since the
    /// output now exists.
    pub fn refresh(&mut self) {
        bulk::follow(&mut self.edits, &self.context);
        goal::follow(&mut self.edits, &self.context);
        self.edits.sync_destination_and_dolby_vision(&self.context);
        self.edits.drop_stale_typed_lines();
        self.plan = plan(&self.edits.spec, &self.context);
        // the encode of a line that does not read holds the parameters of
        // the line that read last. What the table has against those is of
        // text the field no longer holds
        let unread = self.edits.unread_line_errors();
        let of_an_unread_line = |error: &SpecError| match error {
            SpecError::EncoderParameter { track, .. } => (unread.iter()).any(
                |unread| matches!(unread, SpecError::EncoderLine { track: of, .. } if of == track),
            ),
            _ => false,
        };
        self.plan.errors.retain(|error| !of_an_unread_line(error));
        self.plan.errors.extend(unread);
    }
}

/// The session of a file that no job holds, beside the report of the file's
/// last job
pub struct EditableSession<'a> {
    session: &'a mut Session,
    /// The job that ended. `None` for a file without a report
    report: &'a mut Option<JobState>,
}

impl EditableSession<'_> {
    pub fn edits(&self) -> &Edits {
        self.session.edits()
    }

    pub fn plan(&self) -> &Plan {
        self.session.plan()
    }

    /// Has the questions that wait in the file say `questions`, the same ones
    /// with other reasons. It is no edit, so the last one can still be taken
    /// back
    pub fn tell_why(self, questions: Vec<Question>) {
        self.session.edits.questions = questions;
    }

    /// Does [`Session::edit`]. A changed spec or a changed line of
    /// parameters takes the report away, since the report is of the job
    /// before the change
    pub fn edit<R>(self, edit: impl FnOnce(&mut PlanContext, &mut Edits) -> R) -> R {
        let job_of = |edits: &Edits| (edits.spec.clone(), edits.typed_lines.clone());
        let before = (self.report.is_some()).then(|| job_of(self.session.edits()));
        let result = self.session.edit(edit);
        if before.is_some_and(|before| before != job_of(self.session.edits())) {
            *self.report = None;
        }

        result
    }
}

impl EditableSession<'_> {
    /// Does `edit`, which may only be a look around in the file. One that
    /// leaves the edits as they were is none, and the file keeps its revision
    pub fn edit_or_look<R>(self, edit: impl FnOnce(&mut PlanContext, &mut Edits) -> R) -> R {
        let before = self.session.snapshot(false);
        let EditableSession { session, report } = self;
        let editable = EditableSession {
            session: &mut *session,
            report,
        };
        let result = editable.edit(edit);
        session.changed_since(&before);

        result
    }

    /// Puts the file back as it was, its revision too
    pub fn restore(self, before: Snapshot) {
        let EditableSession { session, report } = self;
        let editable = EditableSession {
            session: &mut *session,
            report,
        };
        editable.edit(|context, edits| {
            *edits = before.edits;
            if let Some(before) = before.context {
                *context = before;
            }
        });
        session.revision = before.revision;
    }
}

/// What a line of parameters is for: a track's encoder, and the parameters
/// the spec holds for it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSubject {
    pub codec: VideoCodec,
    pub encoder: VideoEncoder,
    pub parameters: EncoderParameters,
}

impl LineSubject {
    /// The subject of the line of `track` in `spec`. `None` for a track
    /// whose encode is not in expert mode
    pub fn of(spec: &RemuxSpec, track: TrackRef) -> Option<LineSubject> {
        let encode = spec.transform(track).and_then(Intents::video_encode)?;

        LineSubject::of_encode(&encode)
    }

    /// The subject of the line of `encode`. `None` for an encode that is
    /// not in expert mode
    pub fn of_encode(encode: &VideoEncode) -> Option<LineSubject> {
        match &encode.settings {
            EncoderSettings::Expert { parameters, .. } => Some(LineSubject {
                codec: encode.codec,
                encoder: encode.encoder,
                parameters: parameters.clone(),
            }),
            EncoderSettings::Simple { .. } => None,
        }
    }

    /// The set among `sets`, of the sets of the subject's encoder, whose
    /// parameters are the subject's. Where several sets hold them, it is
    /// the set named `last`, or else the first
    pub fn saved_set<'s>(&self, sets: &'s SavedSets, last: Option<&str>) -> Option<&'s SavedSet> {
        let holds = |set: &&SavedSet| set.parameters == self.parameters;
        let of_last = last.and_then(|last| sets.find(self.codec, self.encoder, last));

        (of_last.filter(holds)).or_else(|| sets.of(self.codec, self.encoder).find(holds))
    }
}

/// The saved set that a track's line last came from, or was last saved
/// as, for one encoder
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastSet {
    pub track: TrackRef,
    pub codec: VideoCodec,
    pub encoder: VideoEncoder,
    pub name: String,
}

/// Notes in `last_sets` that the line of `track` came from `set`, or was
/// saved as it
pub fn note_last_set(last_sets: &mut Vec<LastSet>, track: TrackRef, set: &SavedSet) {
    let SavedSet { codec, encoder, .. } = *set;
    last_sets.retain(|last| (last.track, last.codec, last.encoder) != (track, codec, encoder));
    last_sets.push(LastSet {
        track,
        codec,
        encoder,
        name: set.name.clone(),
    });
}

/// The name in `last_sets` for the line of `track` and the encoder of
/// `subject`
fn last_set<'a>(
    last_sets: &'a [LastSet],
    track: TrackRef,
    subject: &LineSubject,
) -> Option<&'a str> {
    let of_the_line = |last: &&LastSet| {
        (last.track, last.codec, last.encoder) == (track, subject.codec, subject.encoder)
    };

    last_sets
        .iter()
        .find(of_the_line)
        .map(|last| last.name.as_str())
}

/// A line of parameters as it was typed
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedLine {
    pub text: String,
    /// Why the line does not read. `None` for a line that reads
    pub problem: Option<String>,
    /// The encode the text stands for. It holds the line's parameters when
    /// the line reads, else those of the line that read last. A line is
    /// forgotten once its track's encode is another
    pub stands_for: LineSubject,
}

/// What a track's encode held for one encoder when the encode left it. It
/// comes back when the encode does
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptSettings {
    pub track: TrackRef,
    pub codec: VideoCodec,
    pub encoder: VideoEncoder,
    /// The quality, the preset and the parallelism
    pub simple: Option<EncoderSettings>,
    /// The line as it was typed. `None` when none was typed
    pub line: Option<String>,
}

/// What the user has done to a file
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edits {
    /// The remux the job will run: kept tracks in output order, with their edits
    pub spec: RemuxSpec,
    /// Excluded tracks, parked with their edits so that including one again
    /// brings its name, language and flags back
    pub parked: Vec<TrackSelection>,
    /// Every selectable track, kept or not, in the order the rows show them;
    pub order: Vec<TrackRef>,
    /// The output path parked while in-place consent is on, so ending
    /// consent restores it
    parked_output: Option<PathBuf>,
    /// The container destination parked while the job only extracts, so
    /// a container edit brings it back
    parked_destination: Option<Destination>,
    /// The Dolby Vision set an encode made when it was switched on, by
    /// track. Switching the encode off takes the set away while it is
    /// still as the encode made it
    pub dv_by_encode: Vec<(TrackRef, DolbyVision)>,
    /// The user's Dolby Vision set that a WebM output refused, by track.
    /// It was parked when the track went into WebM. It comes back when the
    /// track leaves WebM with no set
    pub dv_parked_for_webm: Vec<(TrackRef, DolbyVision)>,
    /// The tracks the container keeps in a WebM file, as of the last
    /// refresh (`Edits::keeps_in_webm`)
    pub kept_in_webm: Vec<TrackRef>,
    /// The line of parameters typed last for each track's encode. The spec
    /// keeps the parameters of the line as it last read, and the plan
    /// holds the job back for a line that does not read
    pub typed_lines: Vec<(TrackRef, TypedLine)>,
    /// What each track's encode held for the encoders it has left
    pub kept_settings: Vec<KeptSettings>,
    /// The saved set that each track's line last came from, or was last
    /// saved as, by encoder. A line whose parameters several sets hold is
    /// that one
    pub last_sets: Vec<LastSet>,
    /// The covers of the input that an attached picture took the place of.
    /// They come back once it is detached
    pub replaced_covers: Vec<u64>,
    /// The user asked among other files for this one to be remuxed even
    /// when nothing in it changes. Only the container then does, so it has
    /// no effect while the output's is the input's
    pub remux_unchanged: bool,
    /// The Dolby Vision that a bulk edit asked for in each video track. An
    /// edit of the track's own Dolby Vision ends it
    pub asked: Vec<Asked>,
    /// The edits of many files that this one takes only with an answer
    pub questions: Vec<Question>,
    /// The tracks that edits of many files pass by
    pub ignored: Vec<TrackRef>,
    /// The user asked for this file to be edited in place together with
    /// others. It is once each of them can be (`bulk::State::settle_in_place`).
    /// The consent that the user gives for the file alone ends it
    pub in_place_with_others: bool,
}

impl Edits {
    pub fn new(spec: RemuxSpec) -> Edits {
        let order: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        let kept_in_webm = (order.iter().copied())
            .filter(|&track| spec.keeps_in_webm(track))
            .collect();

        Edits {
            order,
            spec,
            parked: Vec::new(),
            parked_output: None,
            parked_destination: None,
            dv_by_encode: Vec::new(),
            dv_parked_for_webm: Vec::new(),
            kept_in_webm,
            typed_lines: Vec::new(),
            kept_settings: Vec::new(),
            last_sets: Vec::new(),
            replaced_covers: Vec::new(),
            remux_unchanged: false,
            asked: Vec::new(),
            questions: Vec::new(),
            ignored: Vec::new(),
            in_place_with_others: false,
        }
    }

    /// The name of the saved set that the line of `track` last came from,
    /// or was last saved as, for the encoder of `subject`
    pub fn last_set(&self, track: TrackRef, subject: &LineSubject) -> Option<&str> {
        last_set(&self.last_sets, track, subject)
    }

    /// Notes that the line of `track` came from `set`, or was saved as it
    pub fn note_last_set(&mut self, track: TrackRef, set: &SavedSet) {
        note_last_set(&mut self.last_sets, track, set);
    }

    /// The line typed last for the encode of `track`
    pub fn typed_line(&self, track: TrackRef) -> Option<&TypedLine> {
        let held = self.typed_lines.iter().find(|(of, _)| *of == track);

        held.map(|(_, line)| line)
    }

    /// Forgets each typed line whose track's encode is no longer the one
    /// it stands for
    pub fn drop_stale_typed_lines(&mut self) {
        let spec = &self.spec;
        self.typed_lines.retain(|(track, line)| {
            LineSubject::of(spec, *track).as_ref() == Some(&line.stands_for)
        });
    }

    /// Gives each video encode whose line is one of `sets` the name of
    /// that set, and takes the name from each whose line is none of them.
    /// A line that several sets hold is the one it last came from or was
    /// saved as (`LineSubject::saved_set`). A line that does not read is
    /// no set. Returns whether a name changed
    pub fn name_saved_sets(&mut self, sets: &SavedSets) -> bool {
        let mut changed = false;
        for transform in &mut self.spec.transforms {
            let Intents::Video(video) = &mut transform.intents else {
                continue;
            };
            let Some(encode) = video.encode.as_mut() else {
                continue;
            };
            let Some(subject) = LineSubject::of_encode(encode) else {
                continue;
            };

            let track = transform.track;
            let unread = self.typed_lines.iter().any(|(of, typed)| {
                *of == track && typed.stands_for == subject && typed.problem.is_some()
            });
            let last = last_set(&self.last_sets, track, &subject);
            let set = subject.saved_set(sets, last).filter(|_| !unread);
            let name = set.map(|set| set.name.trim().to_owned());
            if encode.settings.saved_set() != name.as_deref() {
                encode.settings.set_saved_set(name);
                changed = true;
            }
        }

        changed
    }

    /// What holds the job back for each typed line that does not read
    pub fn unread_line_errors(&self) -> Vec<SpecError> {
        let errors = self.typed_lines.iter().filter_map(|(track, line)| {
            let (track, problem) = (*track, line.problem.clone()?);
            Some(SpecError::EncoderLine { track, problem })
        });

        errors.collect()
    }

    /// Makes the destination and the Dolby Vision sets follow the edits:
    /// `sync_destination`, the sets of the tracks that went into WebM or out
    /// of it, then the end of an in-place consent that no longer holds
    pub fn sync_destination_and_dolby_vision(&mut self, context: &PlanContext) {
        self.sync_destination(context);
        // a changed set may start or end the job's changes to the container
        if crate::workbench::match_dolby_vision_to_webm(self, context) {
            self.sync_destination(context);
        }

        if self.spec.in_place() && !self.in_place_possible(context) {
            self.set_in_place(false);
        }
    }

    /// The job with a new file at the output path, whatever it writes now.
    /// Its container holds every edit. A job in place leaves out of the file
    /// what only its extractions carry
    pub fn written_anew(&self) -> RemuxSpec {
        RemuxSpec {
            destination: Destination::new_file(self.output_path()),
            ..self.spec.clone()
        }
    }

    /// Whether the file can be edited in place and get every edit. One that
    /// is converted for an extraction would keep its own track
    pub fn in_place_possible(&self, context: &PlanContext) -> bool {
        self.written_anew().in_place_possible(context)
    }

    /// Where the job's new file goes. A job that writes none has the path
    /// that it takes once it does
    pub fn output_path(&self) -> PathBuf {
        let destination = match &self.spec.destination {
            Destination::Untouched => self.parked_destination.as_ref(),
            destination => Some(destination),
        };
        let parked = self.parked_output.as_ref();
        let path = match destination {
            Some(Destination::NewFile { path }) => Some(path),
            _ => parked,
        };

        path.cloned()
            .unwrap_or_else(|| default_output(&self.spec.input))
    }

    /// Has the job's new file go to `path`, now or once it writes one
    pub fn set_output_path(&mut self, path: PathBuf) {
        let destination = match (&mut self.spec.destination, &mut self.parked_destination) {
            (Destination::Untouched, Some(parked)) => parked,
            (destination, _) => destination,
        };
        match destination {
            Destination::InPlace => self.parked_output = Some(path),
            destination => *destination = Destination::new_file(path),
        }
    }

    /// Whether the container, written anew, keeps `track` in a WebM file.
    /// It counts for a job in place and one that only extracts too, since a
    /// Dolby Vision set has them write the new file
    pub fn keeps_in_webm(&self, track: TrackRef) -> bool {
        Container::of(&self.output_path()) == Container::Webm && self.spec.track(track).is_some()
    }

    /// `Untouched` while the spec extracts and changes nothing else,
    /// the actual destination when the spec does something to the container.
    pub fn sync_destination(&mut self, context: &PlanContext) {
        let extract_only = !self.spec.extracts.is_empty() && !self.touches_container(context);

        if extract_only && self.spec.destination.writes_container() {
            let parked = std::mem::replace(&mut self.spec.destination, Destination::Untouched);
            self.parked_destination = Some(parked);
        } else if !extract_only && !self.spec.destination.writes_container() {
            self.spec.destination = self
                .parked_destination
                .take()
                .unwrap_or_else(|| Destination::new_file(default_output(&self.spec.input)));
        }
    }

    /// The container of the output while it is not the one of the input
    pub fn new_container(&self, context: &PlanContext) -> Option<Container> {
        let input = Container::of_input(&self.spec.input, &context.sources[0]);
        let output = Container::of(&self.output_path());

        (input != Some(output)).then_some(output)
    }

    /// Whether the file is remuxed although nothing in it changes
    pub fn remuxes_unchanged(&self, context: &PlanContext) -> bool {
        self.remux_unchanged && self.new_container(context).is_some()
    }

    /// Whether the edits change the output container.
    fn touches_container(&self, context: &PlanContext) -> bool {
        self.remuxes_unchanged(context)
            || changes(&self.written_anew(), context)
                .iter()
                .any(Change::touches_container)
    }

    /// Back to the identity remux; only the container destination
    /// survives, with in-place consent ended
    pub fn reset(&mut self, info: &MediaInfo) {
        if let Some(destination) = self.parked_destination.take() {
            self.spec.destination = destination;
        }

        self.set_in_place(false);
        *self = Edits::new(RemuxSpec::keeping_all_to(
            info,
            self.spec.input.clone(),
            self.spec.destination.clone(),
        ));
    }

    /// Grant or end in-place consent. Granting parks the output path;
    /// ending restores it (or the default output)
    pub fn set_in_place(&mut self, set: bool) {
        match (set, self.spec.in_place()) {
            (true, false) => {
                let parked = std::mem::replace(&mut self.spec.destination, Destination::InPlace);
                if let Destination::NewFile { path } = parked {
                    self.parked_output = Some(path);
                }
            }
            (false, true) => {
                let path = self
                    .parked_output
                    .take()
                    .unwrap_or_else(|| default_output(&self.spec.input));
                self.spec.destination = Destination::new_file(path);
            }
            _ => {}
        }
    }
}

/// A container that a job writes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mkv,
    Webm,
}

impl Container {
    /// The container that a job writes at `path`
    pub fn of(path: &Path) -> Container {
        match wants_webm(path) {
            true => Container::Webm,
            false => Container::Mkv,
        }
    }

    /// The container of `input`, read as `info`. `None` for one that no job
    /// writes, such as MP4
    fn of_input(input: &Path, info: &MediaInfo) -> Option<Container> {
        info.container.is_matroska().then(|| Container::of(input))
    }

    /// The extension of an output in it
    pub fn extension(self) -> &'static str {
        match self {
            Container::Mkv => "mkv",
            Container::Webm => "webm",
        }
    }
}

impl fmt::Display for Container {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Container::Mkv => "MKV",
            Container::Webm => "WebM",
        })
    }
}

/// `<stem>.remux.mkv` beside the input, until the user chooses otherwise
pub fn default_output(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    input.with_file_name(format!("{stem}.remux.mkv"))
}

/// `path` under each file's own name, and without a leading `\\?\`.
/// Windows gives a program a path of more than 260 characters under short
/// names like `LONGNA~1.MKV` on a drive that keeps them, and behind `\\?\`
/// on a drive that keeps none. A file that is not written yet takes its
/// folder's names. Another system's path is left as it is
pub fn under_own_names(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    let path = without_short_names(&path).unwrap_or(path);

    without_verbatim_prefix(path)
}

/// `path` with a file's own name in place of each short name; none where
/// Windows finds neither the file nor its folder
#[cfg(windows)]
fn without_short_names(path: &Path) -> Option<PathBuf> {
    long_form(path).or_else(|| {
        let folder = long_form(path.parent()?)?;

        Some(folder.join(path.file_name()?))
    })
}

/// The long form Windows gives for the path of a file that is there
#[cfg(windows)]
fn long_form(path: &Path) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    use windows::Win32::Storage::FileSystem::GetLongPathNameW;
    use windows::core::HSTRING;

    let short = HSTRING::from(path);
    let mut long = vec![0; short.len() + 1];
    loop {
        // SAFETY: Windows writes no more than the length of `long`
        let length = unsafe { GetLongPathNameW(&short, Some(&mut long)) } as usize;
        match length {
            0 => return None,
            // the length Windows asks for counts the closing zero
            needed if needed >= long.len() => long.resize(needed, 0),
            written => return Some(OsString::from_wide(&long[..written]).into()),
        }
    }
}

/// `path` without a leading `\\?\`, where Windows reads the rest as the
/// same file. A file dialog gives a path of more than 260 characters
/// with that prefix. The prefix stays before a name Windows would read
/// as another, like one that ends in a dot. Another system's path is left
/// as it is
pub fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::path::{Component, Prefix};

        let mut components = path.components();
        let Some(Component::Prefix(prefix)) = components.next() else {
            return path;
        };
        let mut plain = match prefix.kind() {
            Prefix::VerbatimDisk(letter) => OsString::from(format!("{}:", char::from(letter))),
            Prefix::VerbatimUNC(server, share) => {
                let mut start = OsString::from(r"\\");
                start.push(server);
                start.push(r"\");
                start.push(share);
                start
            }
            _ => return path,
        };
        plain.push(components.as_path());

        let read_as_written =
            std::path::absolute(&plain).is_ok_and(|read| read.as_os_str() == plain.as_os_str());
        if read_as_written { plain.into() } else { path }
    }

    #[cfg(not(windows))]
    path
}

/// The error and its causes on one line
pub fn describe(error: &(dyn std::error::Error + 'static)) -> String {
    let mut out = error.to_string();
    let mut source = error.source();

    while let Some(cause) = source {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        source = cause.source();
    }

    out
}

/// The last path component, or the whole path when there is none
pub fn file_name_from_path(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// The file name as a chip shows it, eliding the middle if it is too long
pub fn short_name(path: &Path, max: usize) -> String {
    elide(&file_name_from_path(path), max)
}

/// Collapse the middle of a long name, keeping the start and the extension.
fn elide(name: &str, max: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max {
        return name.to_owned();
    }

    let tail = max * 2 / 5;
    let head = max - tail - 1;
    chars[..head]
        .iter()
        .chain(['…'].iter())
        .chain(&chars[chars.len() - tail..])
        .collect()
}

/// How a file stands with Apply
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    /// Its job can be queued
    Ready,
    /// A job holds the file already
    Held,
    /// The file was not read, or its probe failed
    Unread,
    /// A picked file is read, a crop is detected, or an encoder tries its
    /// line of parameters. The job has to wait for the result
    Waiting,
    /// A job of these edits cannot run, for these reasons
    Refused(Vec<String>),
}

impl FileEntry {
    /// How the file stands with Apply. Every Apply asks here, and so does
    /// everything that counts what an Apply would queue
    pub fn standing(&self) -> Standing {
        if self.held_by_job() {
            return Standing::Held;
        }
        let Probe::Ready(session) = &self.probe else {
            return Standing::Unread;
        };
        if self.waits() {
            return Standing::Waiting;
        }

        let errors = session.plan().errors.iter().map(SpecError::to_string);
        let reasons: Vec<String> = errors.chain(self.line_refusals()).collect();

        match reasons.is_empty() {
            true => Standing::Ready,
            false => Standing::Refused(reasons),
        }
    }

    /// Whether something is still found out that the file's job depends on
    pub fn waits(&self) -> bool {
        let picks = self.picks.iter().any(|pick| pick.failure.is_none());

        picks || self.detecting_crop() || self.trying_lines()
    }

    /// Whether the failed job can run again as it was
    pub fn can_retry(&self) -> bool {
        match (&self.job, &self.probe) {
            (Some(JobState::Failed { lost: None, .. }), _) => self.standing() == Standing::Ready,
            (
                Some(JobState::Failed {
                    lost: Some(lost), ..
                }),
                Probe::Ready(session),
            ) => lost.fits(session),
            _ => false,
        }
    }

    /// Makes the edits that a failed edit in place lost on the file as it
    /// was read again, where they fit
    pub fn bring_back_lost_edits(&mut self) {
        if !self.can_retry() {
            return;
        }
        if let Some(JobState::Failed { lost, .. }) = &mut self.job
            && let Some(lost) = lost.take()
            && let Probe::Ready(session) = &mut self.probe
        {
            session.edit(|context, edits| {
                let read_again = context.sources.swap_remove(0);
                *context = lost.context;
                context.sources[0] = read_again;
                *edits = lost.edits;
            });
        }
    }

    /// Whether a job that waits or runs holds the file. The file then takes
    /// no edits. A job that ended holds nothing
    pub fn held_by_job(&self) -> bool {
        matches!(
            self.job,
            Some(JobState::Queued(_) | JobState::Running { .. })
        )
    }

    /// The session to edit. `None` while a job holds the file, and while
    /// the file has no probe
    pub fn editable(&mut self) -> Option<EditableSession<'_>> {
        if self.held_by_job() {
            return None;
        }

        match &mut self.probe {
            Probe::Ready(session) => Some(EditableSession {
                session,
                report: &mut self.job,
            }),
            _ => None,
        }
    }

    /// Replaces what is known of `track`'s crop detection. `None` forgets
    /// the detection
    pub fn set_crop_detection(&mut self, track: TrackRef, detection: Option<CropDetection>) {
        match detection {
            Some(detection) => self.crop_detections.insert(track, detection),
            None => self.crop_detections.remove(&track),
        };
    }

    /// Whether the trial of the file's lines has yet to end
    pub fn trying_lines(&self) -> bool {
        self.line_trial.as_ref().is_some_and(LineTrial::is_trying)
    }

    /// Why the encoders refuse the file's lines. Empty unless a trial
    /// ended with a refusal
    pub fn line_refusals(&self) -> Vec<String> {
        (self.line_trial.as_ref()).map_or_else(Vec::new, LineTrial::refusals)
    }

    /// Whether a crop detection of one of the file's tracks has yet to end
    pub fn detecting_crop(&self) -> bool {
        self.crop_detections.values().any(CropDetection::is_running)
    }

    /// The crop that `track` is encoded with. The outer `None` is for a
    /// track that is not encoded
    pub fn crop_of(&self, track: TrackRef) -> Option<Option<PictureCrop>> {
        let Probe::Ready(session) = &self.probe else {
            return None;
        };
        let encode = session.edits().spec.transform(track);

        Some(encode.and_then(Intents::video_encode)?.crop)
    }

    pub fn name(&self) -> String {
        file_name_from_path(&self.path)
    }
}

/// What `Files` knows a file by: its absolute path, lower-cased where
/// the file system ignores case, as `spec::same_path` compares them
fn path_key(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    if cfg!(any(windows, target_os = "macos")) {
        absolute.to_string_lossy().to_lowercase().into()
    } else {
        absolute
    }
}

#[derive(Debug, Default)]
pub struct Files {
    entries: Vec<FileEntry>,
    by_path: HashMap<PathBuf, FileId>,
    next_id: u64,
}

impl Files {
    /// The file that is open at `path`, compared as `same_path` does
    pub fn at(&self, path: &Path) -> Option<&FileEntry> {
        self.get(*self.by_path.get(&path_key(path))?)
    }

    /// Open `path`, or find it if it is already open. `true` when the file
    /// needs probing: it is new, or its previous probe failed
    pub fn open(&mut self, path: PathBuf) -> (FileId, bool) {
        if let Some(&id) = self.by_path.get(&path_key(&path)) {
            let file = self.get_mut(id).expect("indexed");
            let retry = matches!(file.probe, Probe::Failed(_));
            if retry {
                file.probe = Probe::Waiting;
            }

            return (id, retry);
        }

        let id = FileId(self.next_id);
        self.next_id += 1;
        self.by_path.insert(path_key(&path), id);
        self.entries.push(FileEntry {
            id,
            path,
            probe: Probe::Waiting,
            job: None,
            picks: Vec::new(),
            crop_detections: HashMap::new(),
            line_trial: None,
            line_trial_turns: 0,
        });
        (id, true)
    }

    pub fn remove(&mut self, id: FileId) -> Option<FileEntry> {
        let at = self.entries.iter().position(|f| f.id == id)?;
        let entry = self.entries.remove(at);
        self.by_path.remove(&path_key(&entry.path));

        Some(entry)
    }

    pub fn get(&self, id: FileId) -> Option<&FileEntry> {
        self.entries.iter().find(|f| f.id == id)
    }

    pub fn get_mut(&mut self, id: FileId) -> Option<&mut FileEntry> {
        self.entries.iter_mut().find(|f| f.id == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut FileEntry> {
        self.entries.iter_mut()
    }
}

/// A job that failed, of a spec that keeps nothing
#[cfg(test)]
pub fn failed_job() -> JobState {
    use remuxkit_core::job::JobError;
    use remuxkit_core::testing::info;

    JobState::Failed {
        run: Run {
            spec: RemuxSpec::keeping_all(&info(Vec::new()), "a.mkv", "out.mkv"),
            warnings: Vec::new(),
            steps: JobSteps::new(Vec::new()),
        },
        error: Arc::new(Error::Job(JobError::Cancelled)),
        took: Duration::ZERO,
        lost: None,
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::error::ProbeError;

    use super::*;

    #[test]
    fn video_extensions_are_case_insensitive_and_exact() {
        assert!(is_video(Path::new("a.mkv")));
        assert!(is_video(Path::new("A.MKV")));
        assert!(is_video(Path::new("dir.d/x.mp4")));
        assert!(!is_video(Path::new("a.mkv.part")));
        assert!(!is_video(Path::new("a.srt")));
        assert!(!is_video(Path::new("mkv")));
    }

    #[test]
    fn a_file_is_ready_only_when_nothing_is_awaited_and_nothing_refuses_its_job() {
        use remuxkit_core::testing::{audio, numbered_matroska_info};

        let mut files = Files::default();
        let (id, _) = files.open("m/in.mkv".into());
        let file = files.get_mut(id).unwrap();
        assert_eq!(file.standing(), Standing::Unread);

        let probe = numbered_matroska_info(vec![audio(0)]);
        file.probe = Probe::ready(probe, Path::new("m/in.mkv"));
        assert_eq!(file.standing(), Standing::Ready);

        file.set_crop_detection(TrackRef::input(0), Some(CropDetection::Running));
        assert_eq!(file.standing(), Standing::Waiting);
        file.set_crop_detection(TrackRef::input(0), Some(CropDetection::NoBars));

        let Probe::Ready(session) = &mut file.probe else {
            unreachable!()
        };
        session.edit(|_, edits| edits.spec.tracks.clear());
        let refused = file.standing();
        assert!(matches!(&refused, Standing::Refused(reasons) if reasons.len() == 1));

        file.job = Some(failed_job());
        assert_eq!(file.standing(), refused, "a job that ended holds nothing");
        file.job = Some(JobState::Queued(Tools::default()));
        assert_eq!(file.standing(), Standing::Held);
    }

    #[test]
    fn lost_edits_come_back_only_to_the_tracks_they_were_made_on() {
        use remuxkit_core::spec::Edit;
        use remuxkit_core::testing::{audio, numbered_matroska_info, subtitle};

        let path = Path::new("m/in.mkv");
        let read = |tracks| Session::new(numbered_matroska_info(tracks), path);
        let failed_after_edit = || {
            let mut lost = read(vec![audio(0), subtitle(1)]);
            lost.edit(|_, edits| edits.spec.title = Edit::Set("New".to_owned()));
            let JobState::Failed {
                run, error, took, ..
            } = failed_job()
            else {
                unreachable!()
            };
            let lost = Some(Box::new(lost));

            JobState::Failed {
                run,
                error,
                took,
                lost,
            }
        };
        let title_after = |tracks| {
            let mut files = Files::default();
            let (id, _) = files.open(path.to_owned());
            let file = files.get_mut(id).unwrap();
            file.job = Some(failed_after_edit());
            assert!(!file.can_retry(), "the file is still read");

            file.probe = Probe::Ready(Box::new(read(tracks)));
            let retries = file.can_retry();
            file.bring_back_lost_edits();
            let Probe::Ready(session) = &file.probe else {
                unreachable!()
            };
            (retries, session.edits().spec.title.clone())
        };

        let same = title_after(vec![audio(0), subtitle(1)]);
        assert_eq!(same, (true, Edit::Set("New".to_owned())));
        assert_eq!(title_after(vec![audio(0)]), (false, Edit::Keep));
    }

    #[test]
    fn a_transform_nothing_carries_ends_the_in_place_consent() {
        use remuxkit_core::spec::{
            DolbyVision, DvTarget, Edit, Intents, TrackRef, TrackTransform, VideoIntents,
        };
        use remuxkit_core::testing::{audio, dolby_vision_7, numbered_matroska_info};

        let probe = numbered_matroska_info(vec![dolby_vision_7(0), audio(1)]);
        let mut session = Session::new(probe, Path::new("in.mkv"));
        session.edit(|_, edits| {
            edits.spec.title = Edit::Set("Retitled".to_owned());
            edits.set_in_place(true);
        });
        assert!(session.edits.spec.in_place(), "a title edit goes in place");

        // in place the file keeps its own track, so the conversion needs
        // the remux: the consent ends and the output comes back
        session.edit(|_, edits| {
            edits.spec.transforms.push(TrackTransform {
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
        });
        assert_eq!(
            session.edits.spec.destination,
            Destination::new_file("in.remux.mkv")
        );
        assert!(
            session.plan.errors.is_empty(),
            "got: {:?}",
            session.plan.errors
        );
    }

    /// The file would keep its own track, and only the extraction would hold
    /// the conversion. So the order of the edits must not matter
    #[test]
    fn a_conversion_ends_the_in_place_consent_beside_its_extraction_too() {
        use remuxkit_core::spec::{
            DolbyVision, DvTarget, Edit, Extraction, Intents, TrackTransform, VideoIntents,
        };
        use remuxkit_core::testing::{audio, dolby_vision_7, numbered_matroska_info};

        let video = TrackRef::input(0);
        let title = |edits: &mut Edits| edits.spec.title = Edit::Set("Retitled".to_owned());
        let convert = |edits: &mut Edits| {
            let dolby_vision = Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            });
            edits.spec.transforms.push(TrackTransform {
                track: video,
                intents: Intents::Video(VideoIntents {
                    dolby_vision,
                    ..VideoIntents::default()
                }),
            });
        };
        let session = || {
            let probe = numbered_matroska_info(vec![dolby_vision_7(0), audio(1)]);
            let mut session = Session::new(probe, Path::new("in.mkv"));
            session.edit(|_, edits| {
                title(edits);
                edits.set_in_place(true);
            });
            session
        };
        let new_file = Destination::new_file("in.remux.mkv");
        let stream = Extraction::track(video, "in.hevc");
        let rpus = Extraction::rpu(video, "in.bin");

        for extraction in [stream, rpus] {
            let extract = |edits: &mut Edits| edits.spec.extracts.push(extraction.clone());

            let mut converted_first = session();
            converted_first.edit(|_, edits| convert(edits));
            converted_first.edit(|_, edits| extract(edits));
            let mut extracted_first = session();
            extracted_first.edit(|_, edits| extract(edits));
            assert!(extracted_first.edits.spec.in_place(), "it changes no track");
            extracted_first.edit(|_, edits| convert(edits));
            for session in [&converted_first, &extracted_first] {
                assert_eq!(session.edits.spec.destination, new_file);
                assert_eq!(session.plan.errors, []);
            }

            // the consent also waits while the job only extracts
            let mut waiting = session();
            waiting.edit(|_, edits| extract(edits));
            waiting.edit(|_, edits| edits.spec.title = Edit::Keep);
            assert_eq!(waiting.edits.spec.destination, Destination::Untouched);
            waiting.edit(|_, edits| convert(edits));
            assert_eq!(waiting.edits.spec.destination, new_file);
            assert_eq!(waiting.plan.errors, []);
        }
    }

    #[test]
    fn an_output_path_set_while_the_job_writes_none_is_there_once_it_does() {
        use remuxkit_core::spec::Extraction;
        use remuxkit_core::testing::{audio, info, plan_context};

        let mut edits = Edits::new(RemuxSpec::keeping_all(
            &info(vec![audio(0)]),
            "m/in.mkv",
            "m/out.mkv",
        ));
        edits.set_in_place(true);
        assert_eq!(edits.output_path(), Path::new("m/out.mkv"));
        edits.set_output_path("other/out.mkv".into());
        assert!(edits.spec.in_place(), "it still writes no new file");
        edits.set_in_place(false);
        assert_eq!(edits.spec.target(), Path::new("other/out.mkv"));

        // parked while the job only extracts
        let context = plan_context(&info(vec![audio(0)]));
        edits.spec.extracts = vec![Extraction::chapters("m/in.xml")];
        edits.sync_destination(&context);
        assert_eq!(edits.spec.destination, Destination::Untouched);
        edits.set_output_path("third/out.mkv".into());
        assert_eq!(edits.spec.destination, Destination::Untouched);
        assert_eq!(edits.output_path(), Path::new("third/out.mkv"));
        edits.spec.extracts.clear();
        edits.sync_destination(&context);
        assert_eq!(edits.spec.target(), Path::new("third/out.mkv"));
    }

    #[test]
    fn the_save_dialog_of_chapters_offers_both_kinds_of_chapter_file() {
        let offered = |subject, path: &str| extensions_to_save_as(subject, Path::new(path));

        assert_eq!(
            offered(ExtractRef::Chapters, "in.chapters.xml"),
            ["xml", "txt"]
        );
        assert_eq!(
            offered(ExtractRef::Chapters, "list.txt"),
            ["txt", "xml"],
            "the kind the path names is the first"
        );
        assert_eq!(offered(ExtractRef::Chapters, "LIST.XML"), ["XML", "txt"]);
        assert_eq!(
            offered(ExtractRef::Attachment(1), "cover.jpg"),
            ["jpg"],
            "an attachment has the one kind"
        );
    }

    #[test]
    fn the_dialogs_offer_each_extension_once() {
        let media = media_extensions();
        for ext in ["mkv", "h264", "ac3", "srt"] {
            assert!(media.contains(&ext), "{ext}");
        }
        let mut unique = media.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), media.len(), "a container is listed once");

        let audio = extensions(TrackKind::Audio);
        assert!(audio.contains(&"ac3") && audio.contains(&"mkv"));
        assert!(!audio.contains(&"srt"), "a class dialog stays on its class");
    }

    /// No dialog offers a kind of file that no reader of the muxer takes:
    /// ASF, a bare AV1 stream of OBUs, a bare VC-1 stream, the DTS-HD
    /// container, WebVTT and USF. A folder dropped on the window opens none
    /// of them
    #[test]
    fn the_dialogs_offer_no_kind_that_no_reader_takes() {
        let kinds = [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle];
        let mut offered = media_extensions();
        offered.extend(kinds.into_iter().flat_map(extensions));
        for refused in ["wmv", "obu", "vc1", "dtshd", "vtt", "usf"] {
            assert!(!offered.contains(&refused), "{refused}");
        }
        assert!(!is_video(Path::new("a.wmv")));
    }

    #[cfg(windows)]
    #[test]
    fn a_long_path_from_a_file_dialog_loses_its_prefix() {
        let plain = |path: &str| without_verbatim_prefix(path.into());

        assert_eq!(plain(r"\\?\D:\films\a.mkv"), Path::new(r"D:\films\a.mkv"));
        assert_eq!(
            plain(r"\\?\UNC\nas\films\a.mkv"),
            Path::new(r"\\nas\films\a.mkv"),
            "a share keeps its server and its name"
        );

        let long = format!(r"D:\{}\{}.mkv", "a".repeat(200), "b".repeat(200));
        assert_eq!(plain(&format!(r"\\?\{long}")), Path::new(&long));
    }

    #[cfg(windows)]
    #[test]
    fn a_path_windows_would_read_as_another_keeps_its_prefix() {
        for kept in [
            r"\\?\D:\films\a.mkv.",
            r"\\?\D:\films\a ",
            r"\\?\D:\films\..\a.mkv",
            r"\\?\D:\films\nul",
            r"\\?\Volume{4c1b02c1-d990-11dc-99ae-806e6f6e6963}\a.mkv",
        ] {
            assert_eq!(without_verbatim_prefix(kept.into()), Path::new(kept));
        }
    }

    #[test]
    fn a_path_without_the_prefix_is_left_as_it_is() {
        for path in ["film.mkv", "films/a.mkv", r"D:\films\a.mkv"] {
            assert_eq!(without_verbatim_prefix(path.into()), Path::new(path));
        }
    }

    /// Two folders and a file, whose names make a path of more than 260
    /// characters
    #[cfg(windows)]
    fn long_names() -> PathBuf {
        let file = format!("{}.mkv", "h".repeat(60));

        ["f".repeat(120), "g".repeat(120), file].iter().collect()
    }

    #[cfg(windows)]
    fn written_under(dir: &Path, names: &Path) -> PathBuf {
        let file = dir.join(names);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"").unwrap();

        file
    }

    /// `path` under the short names Windows keeps for its files, as a
    /// program is given a path of more than 260 characters. A drive that
    /// keeps no short names gives the path as it is
    #[cfg(windows)]
    fn under_short_names(path: &Path) -> PathBuf {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        use windows::Win32::Storage::FileSystem::GetShortPathNameW;
        use windows::core::HSTRING;

        // Windows reads a path of this length behind the prefix alone
        let long = HSTRING::from(std::fs::canonicalize(path).unwrap().as_path());
        let mut short = vec![0; long.len() + 1];
        // SAFETY: Windows writes no more than the length of `short`
        let written = unsafe { GetShortPathNameW(&long, Some(&mut short)) } as usize;
        assert!(written > 0 && written < short.len(), "a short path");

        without_verbatim_prefix(OsString::from_wide(&short[..written]).into())
    }

    #[cfg(windows)]
    fn has_verbatim_prefix(path: &Path) -> bool {
        path.as_os_str().to_string_lossy().starts_with(r"\\?\")
    }

    #[cfg(windows)]
    #[test]
    fn a_path_under_short_names_comes_back_under_the_files_own_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = written_under(dir.path(), &long_names());

        let read = under_own_names(under_short_names(&file));

        assert!(read.ends_with(long_names()), "{read:?}");
        assert!(!has_verbatim_prefix(&read), "{read:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_long_path_behind_the_prefix_comes_back_plain_under_the_files_own_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = written_under(dir.path(), &long_names());
        let behind_prefix = std::fs::canonicalize(&file).unwrap();
        assert!(has_verbatim_prefix(&behind_prefix));

        let read = under_own_names(behind_prefix);

        assert!(read.ends_with(long_names()), "{read:?}");
        assert!(!has_verbatim_prefix(&read), "{read:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_file_that_is_not_written_yet_takes_its_folders_own_names() {
        let dir = tempfile::tempdir().unwrap();
        let file = written_under(dir.path(), &long_names());
        let folder = under_short_names(file.parent().unwrap());

        let read = under_own_names(folder.join("new.mkv"));

        assert!(
            read.ends_with(long_names().with_file_name("new.mkv")),
            "{read:?}"
        );
    }

    #[test]
    fn a_path_to_no_file_and_no_folder_is_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let nowhere = dir.path().join("nowhere").join("FILM~1.MKV");

        assert_eq!(under_own_names(nowhere.clone()), nowhere);
    }

    #[test]
    fn walk_is_sorted_depth_first_and_filtered() {
        let root = tempfile::tempdir().unwrap();
        let mk = |rel: &str| {
            let p = root.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"").unwrap();
            p
        };
        let s2e1 = mk("Season 2/e01.mkv");
        let s1e2 = mk("Season 1/e02.MKV");
        let s1e1 = mk("Season 1/e01.mkv");
        let deep = mk("Season 1/Extras/featurette.mp4");
        mk("Season 1/e01.srt");
        mk("Season 1/e03.mkv.part");
        std::fs::create_dir_all(root.path().join("Season 3")).unwrap();

        let mut batches = Vec::new();
        find_videos(
            &[root.path().to_owned()],
            |b| {
                batches.push(b);
                true
            },
            || false,
        );

        // one batch per directory holding videos, directories depth-first
        // in sorted order, files sorted within
        assert_eq!(
            batches,
            vec![vec![s1e1, s1e2], vec![deep], vec![s2e1]],
            "empty and video-less directories emit nothing"
        );
    }

    #[test]
    fn a_folder_at_a_plus_stands_for_the_files_that_the_section_takes() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        for dir in ["subs", "dubs", "subs/deeper"] {
            std::fs::create_dir(at(dir)).unwrap();
        }
        for file in [
            "movie.mkv",
            "subs/fi.srt",
            "subs/EN.SRT",
            "subs/._en.srt",
            "subs/movie.mkv",
            "subs/cover.jpg",
            "subs/deeper/sv.srt",
            "dubs/movie.mkv",
            "dubs/fr.mkv",
            "dubs/a.ttf",
            "dubs/readme.txt",
        ] {
            std::fs::write(at(file), b"").unwrap();
        }

        let input = at("dubs/movie.mkv");
        let subtitles = |folder: &str| tracks_in(&at(folder), TrackKind::Subtitle, &input);
        assert_eq!(subtitles("subs"), [at("subs/EN.SRT"), at("subs/fi.srt")]);
        assert_eq!(subtitles("dubs"), [at("dubs/fr.mkv")], "no bare stream");
        assert!(subtitles("gone").is_empty());
        assert_eq!(attachments_in(&at("subs")), [at("subs/cover.jpg")]);

        // a file picked with its folder is added once
        let picked = vec![at("subs/fi.srt"), at("subs"), at("other.srt")];
        let files = in_place_of_folders(picked, |_| subtitles("subs"));
        let once = [at("subs/fi.srt"), at("subs/EN.SRT"), at("other.srt")];
        assert_eq!(files, once);
    }

    #[test]
    fn walk_stops_when_told() {
        let root = tempfile::tempdir().unwrap();
        for d in ["a", "b", "c"] {
            let dir = root.path().join(d);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("x.mkv"), b"").unwrap();
        }

        let mut emitted = 0;
        find_videos(
            &[root.path().to_owned()],
            |_| {
                emitted += 1;
                false
            },
            || false,
        );
        assert_eq!(emitted, 1, "a false from emit ends the walk");

        let mut visited = 0;
        find_videos(
            &[root.path().to_owned()],
            |_| {
                visited += 1;
                true
            },
            || true,
        );
        assert_eq!(visited, 0, "cancellation is checked before any directory");
    }

    #[test]
    fn elided_names_keep_their_ends() {
        assert_eq!(elide("subs.srt", 8), "subs.srt", "fits exactly");
        assert_eq!(elide("abcdefghij", 7), "abcd…ij", "3:2 around the ellipsis");
        assert_eq!(elide("ääääääää", 5), "ää…ää", "characters, not bytes");
    }

    fn exit_status() -> std::process::ExitStatus {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        std::process::ExitStatus::from_raw(1)
    }

    #[test]
    fn a_failed_pick_says_what_is_known() {
        let exit = |code| {
            PickFailure::Probe(Arc::new(Error::Probe {
                path: "x".into(),
                source: ProbeError::Exit {
                    status: exit_status(),
                    message: "Invalid data found when processing input".to_owned(),
                    code,
                },
            }))
        };
        let kind = TrackKind::Subtitle;

        assert_eq!(
            exit(Some(AvError::InvalidData)).reason(kind, Path::new("page.html")),
            "not a subtitle or video file",
            "an extension the dialog does not offer"
        );
        assert_eq!(
            exit(Some(AvError::InvalidData)).reason(kind, Path::new("subs.srt")),
            "ffprobe: not a media file or a damaged one",
            "the right kind of file: core's words"
        );
        assert_eq!(
            exit(None).reason(kind, Path::new("page.html")),
            "ffprobe: Invalid data found when processing input",
            "without ffprobe's code the extension proves nothing"
        );

        let spawn = PickFailure::Probe(Arc::new(Error::Probe {
            path: "x".into(),
            source: ProbeError::Spawn(std::io::Error::other("boom")),
        }));
        assert_eq!(
            spawn.reason(kind, Path::new("page.html")),
            "ffprobe cannot be started: boom"
        );
        assert_eq!(
            PickFailure::NoTracks.reason(TrackKind::Audio, Path::new("x.mkv")),
            "no audio tracks"
        );
    }

    #[test]
    fn open_dedupes_and_retries_failures() {
        let mut files = Files::default();
        let (a, new) = files.open("a.mkv".into());
        assert!(new);
        let (again, new) = files.open("a.mkv".into());
        assert_eq!(again, a);
        assert!(!new, "an open file is not probed twice");

        files.get_mut(a).unwrap().probe = Probe::Failed(Arc::new(Error::Probe {
            path: "a.mkv".into(),
            source: remuxkit_core::error::ProbeError::Spawn(std::io::Error::other("boom")),
        }));
        let (retry, new) = files.open("a.mkv".into());
        assert_eq!(retry, a);
        assert!(new, "re-opening a failed file probes it again");
        assert!(matches!(files.get(a).unwrap().probe, Probe::Waiting));

        let (b, _) = files.open("b.mkv".into());
        assert_ne!(a, b);
        assert_eq!(files.iter().count(), 2);
    }
}
