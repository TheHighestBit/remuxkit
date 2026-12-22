//! Edits that give a track a value, whatever it had. A press in a file's own
//! rows and an edit of many files both end here

use remuxkit_core::languages::tag_for;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{MediaInfo, TrackCommon};
use remuxkit_core::spec::{Edit, RemuxSpec, TrackFlag, TrackRef, TrackSelection, kept_values};

use super::update::{include, keep_unextracted_derived, source_track};
use crate::files::Edits;

/// The tracks of a file, kept and excluded
pub struct Tracks<'a> {
    pub spec: &'a mut RemuxSpec,
    pub parked: &'a mut Vec<TrackSelection>,
    pub order: &'a [TrackRef],
    pub sources: &'a [MediaInfo],
}

impl<'a> Tracks<'a> {
    pub fn of(edits: &'a mut Edits, context: &'a PlanContext) -> Tracks<'a> {
        Tracks {
            spec: &mut edits.spec,
            parked: &mut edits.parked,
            order: &edits.order,
            sources: &context.sources,
        }
    }

    pub fn is_kept(&self, track: TrackRef) -> bool {
        self.spec.tracks.iter().any(|t| t.track_ref() == track)
    }

    /// Keeps `track`, or excludes it. An excluded track keeps its edits. A
    /// derived track is excluded only while it is extracted
    pub fn keep(&mut self, track: TrackRef, keep: bool) {
        let is_it = |t: &TrackSelection| t.track_ref() == track;
        if keep {
            if let Some(at) = self.parked.iter().position(is_it) {
                let selection = self.parked.remove(at);
                include(self.spec, self.order, selection, self.sources);
            }
        } else if let Some(at) = self.spec.tracks.iter().position(is_it) {
            self.parked.push(self.spec.tracks.remove(at));
            keep_unextracted_derived(self.spec, self.parked, self.order, self.sources);
        }
    }

    /// Whether the output's `track` has `flag`
    pub fn has_flag(&self, track: TrackRef, flag: TrackFlag) -> Option<bool> {
        let kept = kept_values(track, source_track(self.sources, track)?);

        Some(self.get(track)?.flag(flag).unwrap_or(flag.of(&kept)))
    }

    /// Sets `flag` of `track`, or clears it. The default flag leaves the
    /// others of its kind. An excluded track cannot take it from them
    pub fn set_flag(&mut self, track: TrackRef, flag: TrackFlag, set: bool) {
        if flag == TrackFlag::Default && set {
            // an excluded track is refused, and nothing changes
            let _ = self.spec.make_default(track);
        } else if let Some(selection) = self.selection(track) {
            *selection.flag_mut(flag) = Some(set);
        }
    }

    /// The language tag of the output's `track`, `und` for none
    pub fn language(&self, track: TrackRef) -> Option<String> {
        language_of(self.get(track)?, self.sources)
    }

    /// The name of the output's `track`, empty for none
    pub fn name(&self, track: TrackRef) -> Option<String> {
        let own = kept_values(track, source_track(self.sources, track)?);

        Some(match &self.get(track)?.name {
            Edit::Keep => own.title.clone().unwrap_or_default(),
            Edit::Clear => String::new(),
            Edit::Set(name) => name.clone(),
        })
    }

    pub fn set_language(&mut self, track: TrackRef, tag: String) {
        let Some(source) = source_track(self.sources, track) else {
            return;
        };
        let edited = (own_language(source) != Some(tag.as_str())).then_some(tag);

        if let Some(selection) = self.selection(track) {
            selection.language = edited;
        }
    }

    /// Names `track`. An empty name takes its name away
    pub fn set_name(&mut self, track: TrackRef, name: String) {
        let Some(source) = source_track(self.sources, track) else {
            return;
        };
        let edited = edited_text(name, kept_values(track, source).title.as_deref());

        if let Some(selection) = self.selection(track) {
            selection.name = edited;
        }
    }

    fn get(&self, track: TrackRef) -> Option<&TrackSelection> {
        let mut tracks = self.spec.tracks.iter().chain(self.parked.iter());

        tracks.find(|t| t.track_ref() == track)
    }

    fn selection(&mut self, track: TrackRef) -> Option<&mut TrackSelection> {
        let tracks = self.spec.tracks.iter_mut().chain(self.parked.iter_mut());

        tracks.into_iter().find(|t| t.track_ref() == track)
    }
}

/// The language tag that the output's track of `selection` has, `und` for
/// none
pub fn language_of(selection: &TrackSelection, sources: &[MediaInfo]) -> Option<String> {
    let source = source_track(sources, selection.track_ref())?;
    let own = own_language(source).unwrap_or("und");

    Some(selection.language.as_deref().unwrap_or(own).to_owned())
}

/// The language tag of `track` in its file
fn own_language(track: &TrackCommon) -> Option<&str> {
    let tag = track.language.as_deref().map(tag_for);

    track.language_ietf.as_deref().or(tag)
}

/// Gives the output of `spec` this title. Empty is none
pub fn set_title(spec: &mut RemuxSpec, sources: &[MediaInfo], title: String) {
    spec.title = edited_text(title, sources[0].container.title.as_deref());
}

/// Same text is no edit, nothing is a clear, anything else is set
pub(super) fn edited_text(new: String, source: Option<&str>) -> Edit<String> {
    if new == source.unwrap_or("") {
        Edit::Keep
    } else if new.is_empty() {
        Edit::Clear
    } else {
        Edit::Set(new)
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::testing::{audio, matroska_info, plan_context};

    use super::*;

    const FIRST: TrackRef = TrackRef::input(0);
    const SECOND: TrackRef = TrackRef::input(1);

    /// Two audio tracks, both kept
    fn file() -> (Edits, PlanContext) {
        let probe = matroska_info(vec![audio(0), audio(1)]);
        let spec = RemuxSpec::keeping_all(&probe, "m/in.mkv", "m/out.mkv");

        (Edits::new(spec), plan_context(&probe))
    }

    #[test]
    fn what_is_set_twice_is_as_if_set_once() {
        let (mut edits, context) = file();
        let mut file = Tracks::of(&mut edits, &context);
        for _ in 0..2 {
            file.keep(FIRST, false);
            file.set_flag(SECOND, TrackFlag::Commentary, true);
        }
        assert!(!file.is_kept(FIRST));
        assert_eq!(file.has_flag(SECOND, TrackFlag::Commentary), Some(true));
        assert_eq!(file.parked.len(), 1);

        file.keep(FIRST, true);
        file.keep(FIRST, true);
        let kept: Vec<TrackRef> = edits.spec.tracks.iter().map(|t| t.track_ref()).collect();
        assert_eq!(kept, [FIRST, SECOND]);
    }

    /// The order of the presses does not matter
    #[test]
    fn an_excluded_track_is_edited_too_and_comes_back_with_its_edits() {
        let (mut edits, context) = file();
        let mut file = Tracks::of(&mut edits, &context);
        file.keep(FIRST, false);
        file.set_language(FIRST, "ja".to_owned());
        file.set_name(FIRST, "Stereo".to_owned());
        file.set_flag(FIRST, TrackFlag::Original, true);
        // the default is that of a kept track
        file.set_flag(FIRST, TrackFlag::Default, true);
        file.keep(FIRST, true);

        let back = edits.spec.track_mut(FIRST).unwrap();
        assert_eq!(back.language.as_deref(), Some("ja"));
        assert_eq!(back.name, Edit::Set("Stereo".to_owned()));
        assert_eq!(back.original, Some(true));
        assert_ne!(back.default, Some(true));
    }

    #[test]
    fn the_default_is_one_track_of_its_kind() {
        let (mut edits, context) = file();
        let mut file = Tracks::of(&mut edits, &context);
        file.set_flag(SECOND, TrackFlag::Default, true);

        assert_eq!(file.has_flag(FIRST, TrackFlag::Default), Some(false));
        assert_eq!(file.has_flag(SECOND, TrackFlag::Default), Some(true));
    }
}
