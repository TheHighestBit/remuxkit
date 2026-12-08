use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::{ChapterRow, Chapters, MatroskaFile};

use super::Step;
use super::chapter_check::{counted, difference, held_of_output};
use super::graph::Node;
use crate::chapter_file::{self, ChapterFile, ChapterFileFormat};
use crate::job::{Divergence, JobError, JobOutcome};
use crate::local::Sink;
use crate::plan::PlanContext;
use crate::probe::SourceChapters;
use crate::spec::{Destination, Extraction, ListedChapters, RemuxSpec};

/// The chapters of a file, written into a chapter file
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChapterExport {
    pub(crate) chapters: ExportedChapters,
    /// The chapter file
    pub(crate) path: PathBuf,
    pub(crate) format: ChapterFileFormat,
}

/// Where a chapter export takes its chapters
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExportedChapters {
    /// The Chapters this Matroska file holds when the export is written
    OfMatroska(PathBuf),
    /// These chapters, which a probe lists of a file that is not Matroska
    Listed(Vec<ChapterRow>),
}

/// The chapter file `spec` extracts the chapters into
fn chapter_file_of(spec: &RemuxSpec) -> Option<&PathBuf> {
    spec.extracts
        .iter()
        .find_map(|extraction| match extraction {
            Extraction::Chapters { path } => Some(path),
            _ => None,
        })
}

impl ChapterExport {
    fn new(chapters: ExportedChapters, path: &Path) -> ChapterExport {
        ChapterExport {
            chapters,
            path: path.to_owned(),
            format: ChapterFileFormat::written_at(path),
        }
    }
}

/// The step that writes the chapter file of `spec`, where its job writes a
/// new file or leaves its input as it is. It reads the new file, so the
/// chapter file holds the chapters the output has, the UIDs the mux drew
/// among them. `None` for a spec that extracts no chapters, and for an
/// edit in place, whose step writes the chapter file itself
pub(super) fn node(spec: &RemuxSpec, context: &PlanContext) -> Option<Node> {
    let chapter_file = chapter_file_of(spec)?;
    let (chapters, read) = match &spec.destination {
        Destination::NewFile { path } => (ExportedChapters::OfMatroska(path.clone()), path),
        Destination::Untouched => {
            let input = context.sources.first()?;
            let chapters = match input.container.is_matroska() {
                true => ExportedChapters::OfMatroska(spec.input.clone()),
                false => ExportedChapters::Listed(rows_of(&input.chapters)),
            };
            (chapters, &spec.input)
        }
        Destination::InPlace => return None,
    };
    let export = ChapterExport::new(chapters, chapter_file);

    Some(Node {
        reads: vec![read.clone()],
        writes: vec![export.path.clone()],
        rewrites: None,
        step: Step::ExportChapters(Box::new(export)),
    })
}

/// The chapter file an edit in place of `spec` writes of its file, once
/// the file is edited
pub(super) fn of_edited_file(spec: &RemuxSpec) -> Option<ChapterExport> {
    let chapters = ExportedChapters::OfMatroska(spec.input.clone());

    Some(ChapterExport::new(chapters, chapter_file_of(spec)?))
}

/// The chapters a probe lists of a file that is not Matroska, as new rows.
/// Such a file gives its chapters no UID
fn rows_of(chapters: &SourceChapters) -> Vec<ChapterRow> {
    let list = match chapters {
        SourceChapters::Plain(list) => list.as_slice(),
        SourceChapters::None | SourceChapters::Other { .. } => &[],
    };
    let rows = list.iter().map(|chapter| ChapterRow {
        uid: None,
        start: Duration::from_nanos(chapter.nanos),
        name: chapter.name.clone(),
    });

    rows.collect()
}

/// The chapters `export` writes, read now. `None` for a file without any
fn chapters_of(export: &ChapterExport) -> Result<Option<Chapters>, muxkit::Error> {
    match &export.chapters {
        ExportedChapters::OfMatroska(path) => {
            let file = MatroskaFile::open(File::open(path)?)?;

            Ok(file.chapters().cloned())
        }
        ExportedChapters::Listed(rows) if rows.is_empty() => Ok(None),
        ExportedChapters::Listed(rows) => Chapters::of_rows(None, rows).map(Some),
    }
}

/// Writes the chapter file of `export`. Returns why nothing was written,
/// where the file holds no chapters, or holds chapters the text format
/// cannot state. Validation refuses both by the probe of the job's input,
/// so either means the output is not what the plan foretold
pub(super) fn write(export: &ChapterExport) -> Result<Option<String>, muxkit::Error> {
    let Some(chapters) = chapters_of(export)? else {
        let unwritten = "there are no chapters to extract, and the chapter file is left empty";

        return Ok(Some(unwritten.to_owned()));
    };
    let Some(text) = chapter_file::written(&chapters, export.format) else {
        let unwritten = "the chapters are more than a list of times and names, which the text \
                         format cannot state, and the chapter file is left empty";

        return Ok(Some(unwritten.to_owned()));
    };

    std::fs::write(&export.path, text)?;

    Ok(None)
}

/// `export` as a job's work
pub(super) fn run(export: &ChapterExport, sink: &Sink) -> Result<JobOutcome, JobError> {
    match write(export) {
        Ok(None) => Ok(JobOutcome::Success),
        Ok(Some(unwritten)) => {
            sink.warning(unwritten);

            Ok(JobOutcome::SuccessWithWarnings)
        }
        Err(muxkit::Error::Io(error)) => Err(JobError::ExtractIo(error)),
        Err(error @ (muxkit::Error::Format(_) | muxkit::Error::Track { .. })) => {
            let reason = error.to_string();
            sink.error(reason.clone());

            Err(JobError::Extract {
                errors: vec![reason],
            })
        }
    }
}

/// How the chapter file `name` differs from the chapters the job of `spec`
/// gives it. `read` is the file as it reads back, or what kept it from
/// being read.
///
/// An XML file is held as the output's chapters are. A text file is held
/// by its times alone, each cut to the millisecond: the format states no
/// finer time, and it trims a name
pub(super) fn check(
    spec: &RemuxSpec,
    context: &PlanContext,
    name: &str,
    format: ChapterFileFormat,
    read: Result<ChapterFile, &'static str>,
) -> Option<Divergence> {
    let input = context.sources.first()?;
    let expected = match spec.destination {
        Destination::Untouched => ListedChapters::of(&input.chapters),
        Destination::NewFile { .. } | Destination::InPlace => {
            held_of_output(spec, input, &context.chapter_files)?
        }
    };
    let found = match read {
        Ok(file) => ListedChapters::of(&file.listed()),
        Err(unread) => {
            return Some(Divergence {
                track: None,
                field: format!("extracted {name}"),
                expected: counted(&expected),
                actual: unread.to_owned(),
            });
        }
    };
    let as_the_format_states = |listed: ListedChapters| match (format, listed) {
        (ChapterFileFormat::Text, ListedChapters::Plain(rows)) => {
            let times = rows.into_iter().map(|(nanos, _)| nanos - nanos % 1_000_000);

            ListedChapters::Plain(times.map(|nanos| (nanos, String::new())).collect())
        }
        (_, listed) => listed,
    };
    let differing = difference(
        &as_the_format_states(expected),
        &as_the_format_states(found),
    )?;

    Some(Divergence {
        field: format!("extracted {name}: {}", differing.field),
        ..differing
    })
}
