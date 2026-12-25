//! What the tracks of a row of the table have in common

use remuxkit_core::bulk::{
    BulkFile, DvOutcome, OrderEvidence, Row, RowFormat, RowKey, ordinal, rows,
};
use remuxkit_core::changes::{Change, TransformChange, profile_and_layer};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::probe::display::channels_label;
use remuxkit_core::spec::{
    AudioEncode, ExtractRef, Hdr10Plus, Intents, TrackFlag, TrackRef, kbps_label,
};

use super::order;
use super::reset::is_edited;
use crate::files::{FileEntry, FileId, Session};
use crate::widgets::Chip;
use crate::workbench::{TrackRow, extracts_track, shown_track};

/// A value of the tracks of a row
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Common<T> {
    Same(T),
    Mixed,
}

impl<T: PartialEq> Common<T> {
    /// What `values` have in common. `None` without a value
    pub fn of(values: impl IntoIterator<Item = T>) -> Option<Common<T>> {
        let mut values = values.into_iter();
        let first = values.next()?;

        Some(match values.all(|value| value == first) {
            true => Common::Same(first),
            false => Common::Mixed,
        })
    }

    pub fn is(&self, value: &T) -> bool {
        matches!(self, Common::Same(of_all) if of_all == value)
    }
}

/// A track of a row, as its own file shows it
pub struct Member<'a> {
    pub file: &'a FileEntry,
    pub track: TrackRef,
    pub shown: TrackRow<'a>,
    /// Edits of the row pass it by
    pub ignored: bool,
    /// It is not as its file has it
    pub edited: bool,
    /// Its stream is not written as it is
    pub transformed: bool,
    /// What becomes of the stream: `→ P8.1`, or `already P8.1`
    pub result: Option<String>,
    /// Whether it is written to a file of its own. `None` where it cannot be
    pub extracted: Option<bool>,
    /// The metadata of its output that is: `RPUs`, `HDR10+`
    pub metadata: Vec<&'static str>,
}

/// One track of each file that has it. An edit of the row reaches them all
pub struct TableRow<'a> {
    pub key: RowKey,
    pub members: Vec<Member<'a>>,
    /// The files whose tracks of this row cannot be told apart
    pub unclear: Vec<Unclear<'a>>,
}

/// A file whose tracks of a row cannot be told apart
pub struct Unclear<'a> {
    pub file: &'a FileEntry,
    pub tracks: Vec<TrackRef>,
    pub ignored: bool,
    /// One of them is not as the file has it
    pub edited: bool,
    each: Vec<Member<'a>>,
}

/// The question of whether the order holds, and the place of the row that it
/// stands under
pub type OrderQuestion = (usize, OrderEvidence);

/// The rows of `files`, files that were read. With them comes what the sizes
/// say of the order of `asked`, a row whose edit waits
pub fn table_rows<'a>(
    files: &[(&'a FileEntry, &'a Session)],
    asked: Option<&RowKey>,
) -> (Vec<TableRow<'a>>, Option<OrderQuestion>) {
    let compared: Vec<BulkFile<'_>> = (files.iter())
        .map(|(_, session)| BulkFile {
            context: session.context(),
            spec: &session.edits().spec,
            order: &session.edits().order,
        })
        .collect();

    let rows = rows(&compared);
    let at = asked.and_then(|key| rows.iter().position(|row| row.key == *key));
    let sessions: Vec<&Session> = files.iter().map(|(_, session)| *session).collect();
    let evidence = at.and_then(|at| order::evidence(at, &rows, &compared, &sessions));
    let question = evidence.and_then(|evidence| Some((*evidence.rows.iter().max()?, evidence)));
    let rows = rows.into_iter().map(|row| table_row(row, files)).collect();

    (rows, question)
}

fn table_row<'a>(row: Row, files: &[(&'a FileEntry, &'a Session)]) -> TableRow<'a> {
    let member = |place: usize, track: TrackRef| {
        let (file, session): (&'a FileEntry, &'a Session) = files[place];

        Some(Member {
            file,
            track,
            ignored: session.edits().ignored.contains(&track),
            edited: is_edited(session.plan(), session.edits(), track),
            transformed: session.edits().spec.transform(track).is_some(),
            shown: shown_track(track, session)?,
            result: result(track, session),
            extracted: extracts_track(session.edits(), session.context(), track),
            metadata: (session.edits().spec.extracts.iter())
                .filter_map(|extract| match extract.subject() {
                    ExtractRef::Rpu(of) if of == track => Some("RPUs"),
                    ExtractRef::Hdr10Plus(of) if of == track => Some("HDR10+"),
                    _ => None,
                })
                .collect(),
        })
    };
    let members = row.members.into_iter();
    let members = members.filter_map(|(place, track)| member(place, track));
    let members = members.collect();
    let unclear = row.unclear.into_iter().map(|(place, tracks)| {
        let (file, session) = files[place];
        let edited = |track: &TrackRef| is_edited(session.plan(), session.edits(), *track);

        Unclear {
            file,
            ignored: tracks
                .iter()
                .any(|track| session.edits().ignored.contains(track)),
            edited: tracks.iter().any(edited),
            each: (tracks.iter())
                .filter_map(|track| member(place, *track))
                .collect(),
            tracks,
        }
    });

    TableRow {
        key: row.key,
        members,
        unclear: unclear.collect(),
    }
}

/// `AC-3 5.1 640 kbps`: what `track` becomes by `encode`
fn encoded(encode: AudioEncode, track: TrackRef, session: &Session) -> String {
    let source = session.context().sources.get(track.source);
    let channels = source.and_then(|source| source.audio(track.id)?.channels);
    let channels = encode.encoded_channels(channels).map(channels_label);
    let facts = channels
        .into_iter()
        .chain(encode.bitrate_kbps.map(kbps_label));

    std::iter::once(encode.codec.to_string())
        .chain(facts)
        .collect::<Vec<_>>()
        .join(" ")
}

/// What becomes of the stream of `track`, and how its timestamps move.
/// Without a change of it, it is what
/// a goal says of the track. `None` when nothing was asked of it
fn result(track: TrackRef, session: &Session) -> Option<String> {
    let of_track = || {
        let changes = session.plan().changes.iter();
        changes.filter_map(|change| match change {
            Change::Transform {
                track: of, change, ..
            } if *of == track => Some(change),
            _ => None,
        })
    };
    let video = (session.edits().spec.transform(track)).and_then(Intents::video_encode);
    let encoded_as = video.and_then(|encode| {
        let source = session.context().sources.get(track.source)?;
        let (width, height) = source.video(track.id)?.shown_size();
        let (width, height) = encode.picture_size(width, height);

        Some(format!("{} {width}×{height}", encode.codec))
    });
    let made = of_track().filter_map(|change| match change {
        TransformChange::DolbyVision {
            to: Some(to),
            to_layer,
            ..
        } => Some(profile_and_layer(*to, *to_layer)),
        TransformChange::DolbyVision { to: None, .. } => Some("no Dolby Vision".to_owned()),
        TransformChange::Hdr10Plus(Hdr10Plus::Drop) => Some("no HDR10+".to_owned()),
        TransformChange::Hdr10Plus(_) => Some("HDR10+".to_owned()),
        TransformChange::AudioEncode { to, .. } => Some(encoded(*to, track, session)),
        _ => None,
    });
    let made: Vec<String> = encoded_as.into_iter().chain(made).collect();
    let made = (!made.is_empty()).then(|| format!("→ {}", made.join(" ")));
    let synced = of_track().find_map(|change| match change {
        TransformChange::TrackSync(sync) => Some(sync.to_string()),
        _ => None,
    });
    let done: Vec<String> = made.into_iter().chain(synced).collect();

    (!done.is_empty()).then(|| done.join(" · ")).or_else(|| {
        let mut asked = session.edits().asked.iter();
        let outcome = asked.find(|asked| asked.track == track)?.outcome.as_ref()?;
        match outcome {
            DvOutcome::Nothing(why) => Some(why.to_string()),
            DvOutcome::Unmet(why) => Some(why.to_string()),
            DvOutcome::Set(_) => None,
        }
    })
}

impl<'a> TableRow<'a> {
    /// The tracks of the row in every file, those of an unclear one too
    pub fn tracks(&self) -> impl Iterator<Item = (FileId, TrackRef)> {
        let members = self
            .members
            .iter()
            .map(|member| (member.file.id, member.track));
        let unclear = self.unclear.iter().flat_map(|unclear| {
            let tracks = unclear.tracks.iter();
            tracks.map(|track| (unclear.file.id, *track))
        });

        members.chain(unclear)
    }

    /// The tracks that tell what the row is: those that an edit reaches.
    /// Where it reaches none before a question is answered, all of them
    pub fn seen(&self) -> impl Iterator<Item = &Member<'a>> {
        let unclear = self.unclear.iter().filter(|_| self.members.is_empty());

        (self.members.iter()).chain(unclear.flat_map(|unclear| &unclear.each))
    }

    /// Every track of the row, those of an unclear file too
    pub fn every(&self) -> impl Iterator<Item = &Member<'a>> {
        let unclear = self.unclear.iter().flat_map(|unclear| &unclear.each);

        self.members.iter().chain(unclear)
    }

    pub fn kind(&self) -> TrackKind {
        self.key.kind()
    }

    /// What the row is called. The HDR format of a video row is left to its
    /// chips
    pub fn title(&self) -> String {
        match &self.key.format {
            RowFormat::Video { codec, size, .. } => format!("{codec} {size}"),
            _ => self.key.title(),
        }
    }

    /// What tells the row from others beside what its columns show, as
    /// chips: what its tracks are for, and their place among those alike
    pub fn told_by(&self) -> Vec<Chip> {
        let name = match self.name() {
            Some(Common::Same(Some(name))) => name.to_lowercase(),
            _ => String::new(),
        };
        // a flag has its own letter while the row is kept
        let kept = self.is_kept();
        let has_letter = |role: &TrackFlag| {
            kept && matches!(role, TrackFlag::Forced | TrackFlag::HearingImpaired)
        };
        let roles = self.key.roles.iter().filter(|role| !has_letter(role));
        let hinted = (self.key.hinted.iter()).filter(|role| {
            let role = role.to_string().to_lowercase();
            !name.contains(&role)
        });
        let roles = roles.map(|role| Chip::new(role.to_string(), |t| t.text_dim));
        let hinted = hinted.map(|role| {
            let tip = format!("Their name says so. They do not have the {role} flag");

            Chip::new(format!("{role} by name"), |t| t.text_dim).tip(Some(tip))
        });
        let source = self.key.copy.map(|_| self.key.without_copy().title());
        let source = source.map(|title| format!("from {title}"));
        let place = self.key.place().map(|place| {
            let tip = "The files have several tracks like this one. Only their order \
                       tells them apart";

            Chip::new(ordinal(place), |t| t.text_dim)
                .tip(Some(tip.to_owned()))
                .stay()
        });

        (roles.chain(hinted))
            .chain(source.map(|words| Chip::new(words, |t| t.text_dim)))
            .chain(place)
            .collect()
    }

    /// The chips of the tracks. One that not all of them have says how many
    /// do: `Atmos 9 of 10`
    pub fn chips(&self) -> Vec<Chip> {
        let mut found: Vec<(&Chip, usize)> = Vec::new();
        for chip in self.seen().flat_map(|member| &member.shown.chips) {
            match found.iter_mut().find(|(of, _)| of.label() == chip.label()) {
                Some((_, count)) => *count += 1,
                None => found.push((chip, 1)),
            }
        }

        let all = self.seen().count();
        let chip = |(at, (chip, count)): (usize, (&Chip, usize))| {
            let chip = match count == all {
                true => chip.clone(),
                false => (chip.clone()).said(format!("{} {count} of {all}", chip.label())),
            };
            // videos are told apart by what they are of HDR
            match at == 0 && self.kind() == TrackKind::Video {
                true => chip.stay(),
                false => chip,
            }
        };
        found.into_iter().enumerate().map(chip).collect()
    }

    /// The tracks that are not as their files have them. The files that are
    /// ignored keep theirs
    pub fn edited_tracks(&self) -> impl Iterator<Item = (FileId, TrackRef)> {
        let members = self.members.iter();
        let members = members.filter(|member| member.edited && !member.ignored);
        let unclear = self.unclear.iter();
        let unclear = unclear.filter(|unclear| unclear.edited && !unclear.ignored);

        (members.map(|member| (member.file.id, member.track))).chain(unclear.flat_map(|unclear| {
            let tracks = unclear.tracks.iter();
            tracks.map(|track| (unclear.file.id, *track))
        }))
    }

    pub fn kept(&self) -> Option<Common<bool>> {
        Common::of(self.seen().map(|member| member.shown.kept))
    }

    /// Whether any of the tracks is kept
    pub fn is_kept(&self) -> bool {
        !self.kept().is_some_and(|kept| kept.is(&false))
    }

    /// Whether the tracks are written to files of their own. `None` where
    /// none of them can be
    pub fn extracted(&self) -> Option<Common<bool>> {
        Common::of(self.seen().filter_map(|member| member.extracted))
    }

    /// What is written to files of their own and has no button in the row, as
    /// chips. One that not all of the tracks have says how many do:
    /// `extracted 9 of 10`
    pub fn extracts(&self) -> Vec<Chip> {
        let all = self.seen().count();
        let told = |words: &str, count: usize| {
            let words = match count {
                0 => return None,
                count if count == all => words.to_owned(),
                count => format!("{words} {count} of {all}"),
            };
            Some(Chip::new(words, |t| t.accent))
        };
        let count = |is: &dyn Fn(&Member<'_>) -> bool| {
            let members = self.seen();
            members.filter(|member| is(member)).count()
        };
        let tracks = count(&|member| member.extracted == Some(true));
        let metadata = ["RPUs", "HDR10+"].map(|of| {
            let count = count(&|member| member.metadata.contains(&of));
            told(&format!("{of} extracted"), count)
        });

        // the button shows that all of them are
        let tracks = told("extracted", tracks).filter(|_| tracks < all);
        tracks
            .into_iter()
            .chain(metadata.into_iter().flatten())
            .collect()
    }

    pub fn language(&self) -> Option<Common<&'a str>> {
        Common::of(self.seen().filter_map(|member| member.shown.language))
    }

    /// The name of the tracks, `None` for tracks without one
    pub fn name(&self) -> Option<Common<Option<&str>>> {
        Common::of(self.seen().map(|member| member.shown.title.as_deref()))
    }

    /// Every flag's state in the output, in [`TrackFlag::ALL`] order
    pub fn flags(&self) -> Vec<(TrackFlag, Common<bool>)> {
        let state = |flag: TrackFlag| {
            let states = self.seen().flat_map(|member| &member.shown.flags);
            Common::of(states.filter(|(of, _)| *of == flag).map(|(_, set)| *set))
        };

        (TrackFlag::ALL.into_iter())
            .filter_map(|flag| Some((flag, state(flag)?)))
            .collect()
    }

    /// The warnings of the tracks, each with the files it is of
    pub fn warnings(&self) -> Vec<(&str, Vec<&FileEntry>)> {
        let mut warnings: Vec<(&str, Vec<&FileEntry>)> = Vec::new();
        for member in &self.members {
            for line in &member.shown.warnings {
                match warnings.iter_mut().find(|(of, _)| of == line) {
                    Some((_, files)) => files.push(member.file),
                    None => warnings.push((line, vec![member.file])),
                }
            }
        }

        warnings
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::{SpatialAudio, Track};
    use remuxkit_core::spec::{Edit, RemuxSpec};
    use remuxkit_core::testing::{audio, dolby_vision_7, hdr10, subtitle, video};

    use super::*;
    use crate::bulk::table::sessions;
    use crate::bulk::testing::rail;
    use crate::files::Files;

    /// A TrueHD track with Atmos, or without
    fn sound(id: u32, name: &str, atmos: bool) -> Track {
        let mut track = audio(id);
        if let Track::Audio(audio) = &mut track {
            audio.common.title = Some(name.to_owned());
            if atmos {
                audio.spatial = SpatialAudio::Atmos {
                    objects: None,
                    bed: None,
                };
            }
        }
        track
    }

    /// Does `check` with the rows of `files`
    fn with_rows(files: &Files, check: impl FnOnce(&[TableRow<'_>])) {
        let files: Vec<&FileEntry> = files.iter().collect();
        let read: Vec<_> = sessions(&files).collect();
        check(&table_rows(&read, None).0);
    }

    fn edit(files: &mut Files, file: usize, change: impl FnOnce(&mut RemuxSpec)) {
        let session = files.iter_mut().nth(file).unwrap().editable().unwrap();
        session.edit(|_, edits| change(&mut edits.spec));
    }

    #[test]
    fn a_row_shows_what_its_tracks_agree_on_and_mixed_where_they_do_not() {
        let mut files = rail(&[
            vec![video(0), sound(1, "Main", true)],
            vec![video(0), sound(1, "Main", false)],
        ]);
        with_rows(&files, |rows| {
            let sound = &rows[1];
            assert_eq!(sound.name(), Some(Common::Same(Some("Main"))));
            assert_eq!(sound.kept(), Some(Common::Same(true)));
            let chips: Vec<String> = sound.chips().iter().map(|c| c.label().to_owned()).collect();
            assert_eq!(chips, ["Atmos 1 of 2"]);
        });

        edit(&mut files, 1, |spec| {
            let track = spec.track_mut(TrackRef::input(1)).unwrap();
            track.name = Edit::Set("Other".to_owned());
            track.language = Some("de".to_owned());
            track.default = Some(true);
        });
        with_rows(&files, |rows| {
            // an edit moves no track to another row
            assert_eq!(rows.len(), 2);
            let sound = &rows[1];
            assert_eq!(sound.name(), Some(Common::Mixed));
            assert_eq!(sound.language(), Some(Common::Mixed));
            let (_, default) = sound.flags()[0];
            assert_eq!(default, Common::Mixed);
        });
    }

    #[test]
    fn a_track_that_is_excluded_stays_on_its_row() {
        let mut files = rail(&[vec![video(0), subtitle(1)], vec![video(0), subtitle(1)]]);
        let session = files.iter_mut().next().unwrap().editable().unwrap();
        session.edit(|_, edits| {
            edits.parked.push(edits.spec.tracks.remove(1));
        });

        with_rows(&files, |rows| {
            assert_eq!(rows[1].members.len(), 2);
            assert_eq!(rows[1].kept(), Some(Common::Mixed));
        });
    }

    #[test]
    fn each_video_track_says_what_the_goal_comes_to() {
        use remuxkit_core::bulk::DvGoal;
        use remuxkit_core::spec::DvTarget;

        let mut files = rail(&[vec![dolby_vision_7(0)], vec![hdr10(0)]]);
        with_rows(&files, |rows| {
            let mut members = rows.iter().flat_map(|row| &row.members);
            assert!(members.all(|member| member.result.is_none()));
        });

        for file in files.iter_mut() {
            let goal = Some(DvGoal::of(DvTarget::Profile81));
            let session = file.editable().unwrap();
            session
                .edit(|context, edits| crate::workbench::goal::ask(edits, context, goal, |_| true));
        }
        with_rows(&files, |rows| {
            let members = rows.iter().flat_map(|row| &row.members);
            let results: Vec<_> = members.map(|member| member.result.as_deref()).collect();
            assert_eq!(results, [Some("→ P8.1"), Some("HDR10 only")]);
        });
    }
}
