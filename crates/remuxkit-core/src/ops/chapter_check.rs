use crate::chapter_file::ChapterFiles;
use crate::job::Divergence;
use crate::probe::MediaInfo;
use crate::probe::display::format_chapter_time;
use crate::spec::{ListedChapters, OutputChapters, RemuxSpec};

/// How the chapters of `output` differ from what the job of `spec` makes
/// of the chapters of `input`, its input. Both are probes. `files` hold
/// what was read of the spec's chapter file.
///
/// Rows the job writes are held by their times and their names, and so
/// are kept chapters that are a plain list. Kept chapters that are no
/// plain list are held by their counts. A chapter file's chapters are
/// held as kept ones are.
///
/// Chapters that ffmpeg's stream of the input carries are not held where
/// the job keeps them. The output has them only with a kept track of the
/// input, and has none of an Ogg file
pub(super) fn check(
    spec: &RemuxSpec,
    input: &MediaInfo,
    output: &MediaInfo,
    files: &ChapterFiles,
) -> Option<Divergence> {
    let kept = spec.chapters.of_output(&input.chapters, files) == OutputChapters::OfInput;
    if kept && !read_by_remuxkit(input) {
        return None;
    }

    let expected = spec.chapters.listed_in_output(&input.chapters, files);
    let found = ListedChapters::of(&output.chapters);
    let same = match (&expected, &found) {
        // a WebM file leaves out what made the chapters no plain list, and
        // a plain list is one edition
        (ListedChapters::Counted { editions, chapters }, ListedChapters::Plain(list)) => {
            *editions == 1 && *chapters == list.len() as u64
        }
        _ => expected == found,
    };
    if same {
        return None;
    }

    let differing = match (&expected, &found) {
        (ListedChapters::Plain(expected), ListedChapters::Plain(found))
            if expected.len() == found.len() =>
        {
            let rows = expected.iter().zip(found).enumerate();
            rows.into_iter()
                .find(|(_, (expected, found))| expected != found)
        }
        _ => None,
    };

    Some(match differing {
        Some((place, (expected, found))) => Divergence {
            track: None,
            field: format!("chapter {}", place + 1),
            expected: shown_row(expected),
            actual: shown_row(found),
        },
        None => Divergence {
            track: None,
            field: "chapters".to_owned(),
            expected: counted(&expected),
            actual: counted(&found),
        },
    })
}

/// Whether one of remuxkit's own readers gives a job the chapters of
/// `input`: its Matroska reader, or its MP4 reader
fn read_by_remuxkit(input: &MediaInfo) -> bool {
    input.container.is_matroska() || input.container.is_mp4()
}

/// A chapter's time and its name. The time is shown to the nanosecond
/// where it has a part of a millisecond
fn shown_row((nanos, name): &(u64, String)) -> String {
    let time = format_chapter_time(*nanos);
    match nanos % 1_000_000 {
        0 => format!("{time} {name:?}"),
        finer => format!("{time}{finer:06} {name:?}"),
    }
}

fn counted(chapters: &ListedChapters) -> String {
    match chapters {
        ListedChapters::None => "(none)".to_owned(),
        ListedChapters::Plain(list) => list.len().to_string(),
        ListedChapters::Counted {
            editions: 1,
            chapters,
        } => format!("{chapters} in 1 edition"),
        ListedChapters::Counted { editions, chapters } => {
            format!("{chapters} in {editions} editions")
        }
    }
}
