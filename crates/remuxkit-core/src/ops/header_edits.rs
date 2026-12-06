use std::collections::HashMap;

use muxkit::EntryEdits;

use crate::changes::Change;
use crate::languages::LanguageTag;
use crate::spec::{Edit, TrackFlag, TrackRef};

/// The edits `changes` makes to each track's entry
pub(super) fn entry_edits(changes: &[Change]) -> HashMap<TrackRef, EntryEdits> {
    let mut entries: HashMap<TrackRef, EntryEdits> = HashMap::new();
    for change in changes {
        match change {
            Change::Flag {
                track, flag, set, ..
            } => {
                let flags = &mut entries.entry(*track).or_default().flags;
                flags.insert((*flag).into(), *set);
            }
            Change::Default { .. } => {
                for (track, set) in change.default_flag_edits() {
                    let flags = &mut entries.entry(track).or_default().flags;
                    flags.insert(TrackFlag::Default.into(), set);
                }
            }
            Change::Language { track, to, .. } => {
                // the plan compiles a spec before validate refuses a tag
                // that does not parse
                if let Ok(tag) = LanguageTag::parse(to) {
                    entries.entry(*track).or_default().language = Some((&tag).into());
                }
            }
            Change::Name { track, to, .. } => {
                let name = to.clone().map_or(Edit::Clear, Edit::Set);
                entries.entry(*track).or_default().name = name;
            }
            _ => {}
        }
    }

    entries
}

/// The title `changes` sets or removes
pub(super) fn title_edit(changes: &[Change]) -> Edit<String> {
    let edit = changes.iter().find_map(|change| match change {
        Change::Title { to, .. } => Some(to.clone().map_or(Edit::Clear, Edit::Set)),
        _ => None,
    });

    edit.unwrap_or(Edit::Keep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::TrackKind;

    /// A name that the job sets is set in the track's entry, and one it
    /// removes is cleared there
    #[test]
    fn a_name_change_sets_or_clears_the_entrys_name() {
        let (named, cleared) = (TrackRef::input(1), TrackRef::input(2));
        let change = |track, to: Option<&str>| Change::Name {
            track,
            kind: TrackKind::Audio,
            from: Some("before".to_owned()),
            to: to.map(str::to_owned),
        };

        let edits = entry_edits(&[change(named, Some("after")), change(cleared, None)]);

        assert_eq!(edits.len(), 2);
        assert_eq!(edits[&named].name, Edit::Set("after".to_owned()));
        assert_eq!(edits[&cleared].name, Edit::Clear);
    }
}
