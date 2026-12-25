//! What the review says of the files that will change taken together: what
//! they lose, and how their outputs differ

use iced::widget::text::Wrapping;
use iced::widget::{column, text};
use remuxkit_core::bulk::{ShapeGroup, compare_shapes, output_shape};

use super::Message;
use crate::files::{FileEntry, Probe, Session};
use crate::jobs::{dim_line, plural};
use crate::theme::{self, Element};
use crate::widgets::{Tone, strip, tipped};

/// How many files a line names before it counts the rest
const NAMED: usize = 3;

/// The warnings of `files`, and how their outputs differ. Empty where there
/// is nothing to say
pub fn view<'a>(files: &[&FileEntry]) -> Vec<Element<'a, Message>> {
    let warnings = warnings(files).into_iter();
    let warnings = warnings.map(|line| strip(line, Tone::Warning));

    warnings.chain(come_out(files)).collect()
}

/// `files` that were read, with what was read
fn sessions<'a>(files: &[&'a FileEntry]) -> Vec<(&'a FileEntry, &'a Session)> {
    let read = files.iter().filter_map(|&file| match &file.probe {
        Probe::Ready(session) => Some((file, &**session)),
        _ => None,
    });

    read.collect()
}

/// `loses its Dolby Atmos · 9 files`, or with the files' names where they
/// are few. The warning of the most files comes first
fn warnings(files: &[&FileEntry]) -> Vec<String> {
    let mut found: Vec<(String, Vec<&FileEntry>)> = Vec::new();
    for (file, session) in sessions(files) {
        let warnings = session.plan().warnings.iter();
        for line in warnings.map(|warning| warning.detail()) {
            match found.iter_mut().find(|(of, _)| *of == line) {
                // one file can be warned of two tracks
                Some((_, files)) if files.last().is_some_and(|last| last.id == file.id) => {}
                Some((_, files)) => files.push(file),
                None => found.push((line, vec![file])),
            }
        }
    }
    found.sort_by_key(|(_, files)| std::cmp::Reverse(files.len()));

    (found.into_iter())
        .map(
            |(line, of)| match of.len() == files.len() && of.len() > NAMED {
                true => format!("{line} · all {}", plural(of.len(), "file")),
                false => format!("{line} · {}", named(&of)),
            },
        )
        .collect()
}

/// The names of `files`, or how many they are
pub fn named(files: &[&FileEntry]) -> String {
    match files.len() {
        ..=NAMED => {
            let names = files.iter().map(|file| file.name());
            names.collect::<Vec<_>>().join(", ")
        }
        count => plural(count, "file"),
    }
}

/// What most outputs hold, and what the others hold in place of it. The
/// outputs of a season should be alike, so this shows an episode that is
/// not. Empty where fewer than a third are alike, as in a folder of films
fn come_out<'a>(files: &[&FileEntry]) -> Option<Element<'a, Message>> {
    let mut read = sessions(files);
    // a file that is only extracted from has no output
    read.retain(|(_, session)| session.edits().spec.destination.writes_container());
    let shapes: Vec<_> = (read.iter())
        .map(|(_, session)| output_shape(&session.edits().spec, session.context()))
        .collect();
    let groups = compare_shapes(&shapes);
    let (most, others) = groups.split_first()?;
    if most.files.len() < 2 || most.files.len() * 3 < read.len() {
        return None;
    }

    let title = text("What comes out")
        .size(theme::text::SMALL)
        .font(theme::font::UI_MEDIUM)
        .style(theme::text::soft);
    let of = |group: &ShapeGroup| -> Vec<&FileEntry> {
        group.files.iter().map(|&place| read[place].0).collect()
    };
    let count = match others.is_empty() {
        true => format!("all {}", plural(read.len(), "file")),
        false => plural(most.files.len(), "file"),
    };
    let line = |files: String, named: Option<String>, holds: String| {
        let files = text(files)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph);
        let files = tipped(files.into(), named);
        column![files, dim_line(holds)].spacing(2).into()
    };
    // the names that a count stands for
    let counted = |files: &[&FileEntry]| {
        let names = files.iter().map(|file| file.name());
        (files.len() > NAMED).then(|| names.collect::<Vec<_>>().join("\n"))
    };
    let others = others.iter().map(|group| {
        let holds = group.differs().unwrap_or_else(|| group.shape.to_string());
        let files = of(group);
        line(named(&files), counted(&files), holds)
    });

    Some(
        column![title, line(count, None, most.shape.to_string())]
            .extend(others)
            .spacing(6)
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use remuxkit_core::bulk::DvGoal;
    use remuxkit_core::spec::{DvTarget, Edit, Extraction, TrackRef};
    use remuxkit_core::testing::{brighter_fel, dolby_vision_7};

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::Edits;
    use crate::workbench::goal;

    #[test]
    fn files_that_are_only_extracted_from_have_nothing_come_out() {
        let mut files = rail(&[vec![dolby_vision_7(0)], vec![dolby_vision_7(0)]]);
        let mut edit = |edit: fn(&mut Edits)| {
            for file in files.iter_mut() {
                let session = file.editable().unwrap();
                session.edit(|_, edits| edit(edits));
            }
            come_out(&files.iter().collect::<Vec<_>>()).is_some()
        };

        assert!(!edit(|edits| {
            let rpu = Extraction::rpu(TrackRef::input(0), "m/in.bin");
            edits.spec.extracts.push(rpu);
        }));
        assert!(edit(|edits| edits.spec.title = Edit::Set("Show".to_owned())));
    }

    #[test]
    fn a_warning_names_the_few_files_it_is_of() {
        let (fel, mel) = (|| vec![brighter_fel(0)], vec![dolby_vision_7(0)]);
        let mut files = rail(&[fel(), mel, fel()]);
        for file in files.iter_mut() {
            let goal = Some(DvGoal::of(DvTarget::Profile81));
            let session = file.editable().unwrap();
            session.edit(|context, edits| goal::ask(edits, context, goal, |_| true));
        }

        let all: Vec<&FileEntry> = files.iter().collect();
        let line = "loses its FEL, which carries extra brightness information";
        assert_eq!(warnings(&all), [format!("{line} · 0.mkv, 2.mkv")]);
    }
}
