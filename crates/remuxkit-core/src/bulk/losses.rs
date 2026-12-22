//! What a file loses when a bulk edit excludes tracks of it that the other
//! files can do without

use std::collections::{HashMap, HashSet};
use std::fmt;

use super::key::{language, roles_by_name};
use super::rows::BulkFile;
use crate::languages;
use crate::probe::TrackKind;
use crate::spec::{Edit, TrackFlag, TrackRef, TrackSelection};

/// What a file has none left of
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Loss {
    Audio,
    /// Audio that is neither a commentary nor an audio description
    MainAudio,
    /// The main audio in a language, by its canonical tag
    MainAudioIn(String),
    /// The subtitles in a language that are not the forced ones
    SubtitlesIn(String),
}

/// `its last main audio in en`
impl fmt::Display for Loss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Loss::Audio => f.write_str("its last audio"),
            Loss::MainAudio => f.write_str("its last main audio"),
            Loss::MainAudioIn(language) => write!(f, "its last main audio in {language}"),
            Loss::SubtitlesIn(language) => write!(f, "its last full subtitles in {language}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLosses {
    /// The file's place in the selection
    pub file: usize,
    /// Never empty. A file that loses all its audio is not said to lose its
    /// main audio, nor one that loses all its main audio a language of it
    pub lost: Vec<Loss>,
}

/// What each of `files` loses when the tracks `excluded` go. Each is a track
/// of the file at a place in the selection. A loss counts only while another
/// file keeps what is lost. So nothing is lost when every file loses the
/// same, or when a file never had what the others have
pub fn losses(files: &[BulkFile<'_>], excluded: &[(usize, TrackRef)]) -> Vec<FileLosses> {
    let excluded: HashSet<&(usize, TrackRef)> = excluded.iter().collect();
    let files: Vec<Vec<Kept>> = (files.iter().enumerate())
        .map(|(place, file)| {
            let stays = |track| !excluded.contains(&(place, track));
            let kept = file.spec.tracks.iter();
            kept.filter_map(|track| Kept::of(file, track, stays(track.track_ref())))
                .collect()
        })
        .collect();

    // whether any file keeps it. The file that loses it does not
    let mut kept_somewhere: HashMap<(Loss, bool), bool> = HashMap::new();
    let mut is_lost = |tracks: &[Kept], loss: &Loss| {
        // a name can call the full subtitles forced, and forced ones have
        // no such name always. The last of either kind counts
        [true, false].into_iter().any(|by_name| {
            let is_it = |track: &Kept| track.is_one_of(loss, by_name);
            let stay = |tracks: &[Kept]| tracks.iter().any(|track| track.stays && is_it(track));
            let mut elsewhere = || {
                let kept = kept_somewhere.entry((loss.clone(), by_name));
                *kept.or_insert_with(|| files.iter().any(|tracks| stay(tracks)))
            };

            tracks.iter().any(is_it) && !stay(tracks) && elsewhere()
        })
    };

    let mut found = Vec::new();
    for (file, tracks) in files.iter().enumerate() {
        let mut lost = Vec::new();
        let goes = |kind| {
            tracks
                .iter()
                .filter(move |track| !track.stays && track.kind == kind)
        };
        let mut add = |loss| {
            let is_new = !lost.contains(&loss) && is_lost(tracks, &loss);
            if is_new {
                lost.push(loss);
            }
            is_new
        };

        if goes(TrackKind::Audio).next().is_some() && !add(Loss::Audio) && !add(Loss::MainAudio) {
            for track in goes(TrackKind::Audio) {
                add(Loss::MainAudioIn(track.language.clone()));
            }
        }
        for track in goes(TrackKind::Subtitle) {
            add(Loss::SubtitlesIn(track.language.clone()));
        }
        if !lost.is_empty() {
            found.push(FileLosses { file, lost });
        }
    }

    found
}

/// A track the job keeps before the edit, as its edits make it
struct Kept {
    kind: TrackKind,
    language: String,
    /// Whether it is a commentary or an audio description, by its flags or
    /// its name
    aside: bool,
    forced: bool,
    forced_by_name: bool,
    /// Whether the edit leaves it
    stays: bool,
}

impl Kept {
    fn of(file: &BulkFile<'_>, track: &TrackSelection, stays: bool) -> Option<Kept> {
        let probe = file.context.sources.get(track.source)?;
        let (kind, common) = probe.track(track.track_ref().id)?;
        let name = match &track.name {
            Edit::Keep => common.title.as_deref().unwrap_or_default(),
            Edit::Set(name) => name,
            Edit::Clear => "",
        };
        let by_name = roles_by_name(name, kind);
        let flagged = |flag: TrackFlag| track.flag(flag).unwrap_or_else(|| flag.of(common));
        let aside = [TrackFlag::Commentary, TrackFlag::VisualImpaired]
            .into_iter()
            .any(|flag| flagged(flag) || by_name.contains(&flag));

        Some(Kept {
            kind,
            language: (track.language.as_deref())
                .map_or_else(|| language(common), languages::canonical),
            aside,
            forced: flagged(TrackFlag::Forced),
            forced_by_name: by_name.contains(&TrackFlag::Forced),
            stays,
        })
    }

    /// Whether the track is of what `loss` names. `by_name` leaves out the
    /// subtitles that only their name calls forced
    fn is_one_of(&self, loss: &Loss, by_name: bool) -> bool {
        let main_audio = self.kind == TrackKind::Audio && !self.aside;
        let forced = self.forced || (by_name && self.forced_by_name);

        match loss {
            Loss::Audio => self.kind == TrackKind::Audio,
            Loss::MainAudio => main_audio,
            Loss::MainAudioIn(language) => main_audio && self.language == *language,
            Loss::SubtitlesIn(language) => {
                self.kind == TrackKind::Subtitle && !forced && self.language == *language
            }
        }
    }
}
