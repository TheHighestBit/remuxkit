//! The pane of the tracks that many files have

use iced::widget::{Id, column};
use remuxkit_core::bulk::takes_rpu_edits;
use remuxkit_core::changes::{TransformChange, dolby_vision_change, profile_and_layer};
use remuxkit_core::encoder_parameters::SavedSets;
use remuxkit_core::ops::probe_as_the_job_reads;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{AudioTrack, TrackKind, VideoTrack};
use remuxkit_core::spec::{
    ExtractRef, FelUse, Intents, Offer, TrackRef, TrackSync, VideoEncode, VideoIntents,
    carries_hdr10plus, carries_rpu, encode_allows_metadata_changes, offers,
};

use super::dolby_vision::{self, ShownRpus};
use super::{
    EncodeOnFacts, LineField, MIXED, PickFacts, Scope, ShownLine, SyncDrafts, VideoEdit, alike,
    class_name, decode_on_picker, encode, encode_on_picker, fel_default_of, goal, hdr10plus,
    hdr10plus_measurable, hdr10plus_present, panel, picked_device, section, sections_panel,
    shown_rpus, switchless_header, sync, video_encode,
};
use crate::files::{CropDetection, Edits, LineStanding, LineTrial};
use crate::focus::{Area as FocusArea, Focus};
use crate::theme::{self, Element, Section};
use crate::widgets;
use crate::workbench::Message;

/// The track of one of the files
#[derive(Clone)]
pub struct ManyTrack<'a> {
    pub track: TrackRef,
    /// The name of the file
    pub file: String,
    pub context: &'a PlanContext,
    pub edits: &'a Edits,
    /// The trial of the file's lines of parameters
    pub line_trial: Option<&'a LineTrial>,
    pub crop_detection: Option<&'a CropDetection>,
}

impl<'a> ManyTrack<'a> {
    pub(super) fn intents(&self) -> Option<&'a Intents> {
        self.edits.spec.transform(self.track)
    }

    fn audio(&self) -> Option<&'a AudioTrack> {
        let source = self.context.sources.get(self.track.source)?;

        source.audio(self.track.id)
    }

    pub(super) fn video(&self) -> Option<&'a VideoTrack> {
        let source = self.context.sources.get(self.track.source)?;

        source.video(self.track.id)
    }
}

/// The RPUs that the output of `track` holds, where they can be edited
fn rpus_of(track: TrackRef, edits: &Edits, context: &PlanContext) -> Option<ShownRpus> {
    if !takes_rpu_edits(track, &edits.written_anew(), context) {
        return None;
    }
    let intents = edits.spec.transform(track);
    let set = intents.and_then(Intents::video);
    let set = set.and_then(|video| video.dolby_vision.clone());
    let read = probe_as_the_job_reads(&edits.spec, context, track, intents)?;

    Some(shown_rpus(
        set.unwrap_or_default(),
        read.video(track.id)?,
        &context.files,
    ))
}

/// Whether the file writes the RPUs or the HDR10+ of a track, as `subject`
/// says, to a file of its own. `None` where its output has none to write
pub fn extracts_metadata(
    edits: &Edits,
    context: &PlanContext,
    subject: ExtractRef,
) -> Option<bool> {
    let spec = &edits.spec;
    let (ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track)) = subject else {
        return None;
    };
    if spec.extracts.iter().any(|of| of.subject() == subject) {
        return Some(true);
    }

    let intents = spec.transform(track);
    let video = intents.and_then(Intents::video);
    let read = probe_as_the_job_reads(spec, context, track, intents)?;
    let probed = read.video(track.id)?;
    let of = &read.container;
    let carried = encode_allows_metadata_changes(probed, video, of)
        && match subject {
            ExtractRef::Rpu(_) => {
                let kept_in_webm = edits.kept_in_webm.contains(&track);
                carries_rpu(probed, video, of, kept_in_webm)
            }
            _ => carries_hdr10plus(probed, video, of),
        };

    carried.then_some(false)
}

/// The pill that extracts the metadata of `tracks` that `subject` names,
/// each to its own file. `None` where no output has any
fn metadata_pill_of_many<'a>(
    tracks: &[ManyTrack<'_>],
    id: Id,
    subject: fn(TrackRef) -> ExtractRef,
    message: fn(TrackRef) -> Message,
    hint: &'static str,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let set = |of: &ManyTrack<'_>| extracts_metadata(of.edits, of.context, subject(of.track));
    let set: Vec<bool> = tracks.iter().filter_map(set).collect();
    let press = message(tracks.first()?.track);
    if set.is_empty() {
        return None;
    }
    let pill = widgets::small_button("Extract").on_press(press);
    let pill = match alike(set.into_iter()) {
        Some(set) => {
            let section = Section::Tracks(Some(TrackKind::Video));
            pill.style(theme::button::extract(section, set))
        }
        None => pill.style(theme::button::pill_of_some),
    };

    Some(focus.control(FocusArea::Right, id, widgets::hinted(pill, hint)))
}

/// Whether `edit`, one of the RPUs or of the bake, is for `track`
pub fn takes_dolby_vision_edit(
    track: TrackRef,
    edits: &Edits,
    context: &PlanContext,
    edit: &VideoEdit,
) -> bool {
    match edit {
        VideoEdit::BakeFel(_) => (context.sources.get(track.source))
            .is_some_and(|source| fel_default_of(track, source).is_some()),
        VideoEdit::CmVersion(_) => rpus_of(track, edits, context).is_some_and(|rpus| rpus.cm_v40),
        _ => rpus_of(track, edits, context).is_some(),
    }
}

/// Whether `track` is offered a Dolby Vision section
pub(super) fn takes_dolby_vision(track: TrackRef, context: &PlanContext) -> bool {
    let source = context.sources.get(track.source);
    let offered = source.map_or_else(Vec::new, |source| offers(track, source));

    offered
        .iter()
        .any(|offer| matches!(offer, Offer::DolbyVision { .. }))
}

/// The Dolby Vision section of `tracks`, for the ones that are offered it.
/// `None` without any. `on` says that its switch was turned on, which no
/// track tells while nothing is set. Beside encodes that keep the metadata
/// from changing it holds the Bake FEL row alone, as that of a single track
fn dolby_vision_section<'a>(
    tracks: &[ManyTrack<'_>],
    on: bool,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let offered = tracks.iter();
    let offered = offered.filter(|of| takes_dolby_vision(of.track, of.context));
    let tracks: Vec<ManyTrack<'_>> = offered.cloned().collect();
    let first = tracks.first()?.track;
    let with_fel: Vec<(FelUse, Option<VideoEncode>)> = (tracks.iter())
        .filter_map(|of| {
            let source = of.context.sources.get(of.track.source)?;
            let default = fel_default_of(of.track, source)?;
            Some((default, of.intents().and_then(Intents::video_encode)))
        })
        .collect();
    let bake = (!with_fel.is_empty()).then(|| {
        let encodes = with_fel.iter().filter_map(|(default, encode)| {
            Some(dolby_vision::bakes_fel(encode.as_ref()?, *default))
        });
        let baked: Vec<bool> = encodes.collect();
        let baked = (!baked.is_empty()).then(|| baked.iter().all(|baked| *baked));

        dolby_vision::bake_fel_row(first, baked, focus)
    });
    let summary = dolby_vision_summary(&tracks);
    if !tracks.iter().any(metadata_changes) {
        let header = switchless_header("Dolby Vision", summary);

        return bake.map(|bake| section(column![header, bake].spacing(8), true));
    }

    let is_set = |of: &ManyTrack<'_>| {
        let video = of.intents().and_then(Intents::video);
        let asked = of.edits.asked.iter().any(|asked| asked.track == of.track);

        asked || video.is_some_and(|video| video.dolby_vision.is_some())
    };
    let on = on || tracks.iter().any(is_set);
    let extract = metadata_pill_of_many(
        &tracks,
        dolby_vision::EXTRACT,
        ExtractRef::Rpu,
        Message::ExtractRpu,
        "Also writes each output's RPUs to a file",
        focus,
    );
    let header = super::header(
        focus,
        dolby_vision::SWITCH,
        "Dolby Vision",
        on,
        move |on| Message::VideoEdit(first, VideoEdit::DolbyVision(on)),
        summary,
        extract,
    );
    if !on {
        return Some(section(header, false));
    }

    let rpus = tracks.iter();
    let rpus = rpus.filter_map(|of| rpus_of(of.track, of.edits, of.context));
    let rpus: Vec<ShownRpus> = rpus.collect();
    let rows = match rpus.is_empty() {
        true => Vec::new(),
        false => dolby_vision::rpu_rows(first, &rpus, focus),
    };
    let body = column![header]
        .extend(goal::rows(&tracks, focus))
        .extend(bake)
        .extend(rows);

    Some(section(body.spacing(8), true))
}

/// Whether the encode of the track lets its metadata change
fn metadata_changes(of: &ManyTrack<'_>) -> bool {
    let intents = of.intents();
    let video = intents.and_then(Intents::video);
    let read = probe_as_the_job_reads(&of.edits.spec, of.context, of.track, intents);

    read.is_some_and(|read| {
        let probed = read.video(of.track.id);

        probed.is_some_and(|probed| encode_allows_metadata_changes(probed, video, &read.container))
    })
}

/// The header's line: that of a single track where `tracks` agree. Otherwise
/// how many of them change, and to what: `8/11 → P8.1`
fn dolby_vision_summary(tracks: &[ManyTrack<'_>]) -> String {
    let of_track = |of: &ManyTrack<'_>| {
        let intents = of.intents();
        let unset = VideoIntents::default();
        let video = intents.and_then(Intents::video).unwrap_or(&unset);
        let spec = &of.edits.spec;
        let read = probe_as_the_job_reads(spec, of.context, of.track, intents)?;
        let probed = read.video(of.track.id)?;
        let into = spec.written_into(of.track);
        let change = dolby_vision_change(video, probed, &read.container, &of.context.files, into);
        let to = change.as_ref().map(|change| match change {
            TransformChange::DolbyVision {
                to: Some(to),
                to_layer,
                ..
            } => profile_and_layer(*to, *to_layer),
            _ => "none".to_owned(),
        });
        let layer = probed.rpu.and_then(|rpu| rpu.enhancement);
        let from = probed.hdr.dolby_vision_profile();

        Some((dolby_vision::summary_of(from, layer, change.as_ref()), to))
    };
    let each: Vec<(String, Option<String>)> = tracks.iter().filter_map(of_track).collect();
    if let Some(summary) = alike(each.iter().map(|(summary, _)| summary)) {
        return summary.clone();
    }

    let made: Vec<&String> = each.iter().filter_map(|(_, to)| to.as_ref()).collect();
    let count = format!("{}/{}", made.len(), tracks.len());
    match alike(made.iter()) {
        _ if made.is_empty() => MIXED.to_owned(),
        Some(to) => format!("{count} → {to}"),
        None => format!("{count} change"),
    }
}

/// What the HDR10+ of the track is and can become. `None` where nothing of
/// it can change without a file
fn hdr10plus_facts(of: &ManyTrack<'_>) -> Option<hdr10plus::Facts> {
    let intents = of.intents();
    let video = intents.and_then(Intents::video);
    let read = probe_as_the_job_reads(&of.edits.spec, of.context, of.track, intents)?;
    let probed = read.video(of.track.id)?;
    let facts = hdr10plus::Facts {
        present: hdr10plus_present(of.track, &read),
        measurable: hdr10plus_measurable(of.track, &read),
        carried: carries_hdr10plus(probed, video, &read.container),
    };
    let changes = encode_allows_metadata_changes(probed, video, &read.container);

    (changes && (facts.present || facts.measurable)).then_some(facts)
}

/// What the switch of the HDR10+ section of `tracks` sets
/// (`hdr10plus::first_edit`)
pub fn first_hdr10plus(tracks: &[ManyTrack<'_>]) -> Option<VideoEdit> {
    let facts: Vec<_> = tracks.iter().filter_map(hdr10plus_facts).collect();

    hdr10plus::first_edit(&facts)
}

/// The HDR10+ section of `tracks`, for the ones whose HDR10+ can change. `on`
/// says that its switch was turned on
fn hdr10plus_section<'a>(
    tracks: &[ManyTrack<'_>],
    on: bool,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let shown = tracks.iter().filter_map(|of| {
        let video = of.intents().and_then(Intents::video);

        Some((
            hdr10plus_facts(of)?,
            video.and_then(|video| video.hdr10plus.clone()),
        ))
    });
    let shown: Vec<_> = shown.collect();
    let extract = metadata_pill_of_many(
        tracks,
        hdr10plus::EXTRACT,
        ExtractRef::Hdr10Plus,
        Message::ExtractHdr10Plus,
        "Also writes each output's HDR10+ to a JSON file",
        focus,
    );

    hdr10plus::view_of_many(tracks.first()?.track, &shown, on, extract, focus)
}

/// Whether `track` is offered a video encode
pub fn takes_encode(track: TrackRef, context: &PlanContext) -> bool {
    let source = context.sources.get(track.source);
    let offered = source.map_or_else(Vec::new, |source| offers(track, source));

    offered
        .iter()
        .any(|offer| matches!(offer, Offer::VideoEncode { .. }))
}

/// What was typed and switched in the pane, beside what the tracks have
#[derive(Default)]
pub struct Typed<'a> {
    /// The field of the line of parameters that the encodes of video tracks
    /// share
    pub line: Option<&'a LineField>,
    /// The fields of the sync, for audio and subtitles
    pub sync: Option<&'a SyncDrafts>,
    /// Dolby Vision was switched on, though nothing of it may be set yet
    pub dolby_vision: bool,
    /// The same of HDR10+
    pub hdr10plus: bool,
}

/// The tracks that the pane of many files is about
pub struct Subject<'a> {
    pub kind: TrackKind,
    /// It is of every kept track of the kind, and not of a row
    pub every: bool,
    /// The lines under the heading, which say more of them
    pub about: Element<'a, Message>,
}

/// `‹ Back · AUDIO · PROCESSING`, or `‹ Back · all AUDIO · PROCESSING`, and
/// under it the transforms that `tracks` are offered. A message names the
/// first of the tracks, and is about them all. The pane of video tracks ends
/// with what every job decodes on and encodes on
pub fn processing_of_many<'a>(
    subject: Subject<'a>,
    tracks: &[ManyTrack<'_>],
    typed: Typed<'a>,
    picks: PickFacts<'_>,
    focus: &Focus,
) -> Element<'a, Message> {
    let Subject { kind, every, about } = subject;
    let all = every.then(|| "all".to_owned());
    let heading = super::heading(all, class_name(kind).to_owned(), Some(kind), focus);

    let (sections, pickers) = match kind {
        TrackKind::Video => video_sections(tracks, &typed, picks, focus),
        TrackKind::Audio | TrackKind::Subtitle => {
            // an encode depends on what each track is, so all of them share
            // the sync alone
            let encode = (!every).then(|| encode_section(tracks, focus)).flatten();
            let sync = typed.sync.zip(tracks.first()).map(|(drafts, first)| {
                let syncs = tracks.iter();
                let syncs = syncs.map(|of| of.intents().and_then(Intents::sync));
                let syncs: Vec<Option<TrackSync>> = syncs.collect();

                sync::view(Scope::Track(first.track), kind, &syncs, drafts, focus)
            });

            (encode.into_iter().chain(sync).collect(), None)
        }
    };

    column![heading, about, sections_panel(sections.into_iter())]
        .extend(pickers)
        .spacing(12)
        .into()
}

/// The encode of `tracks`. `None` unless they are audio tracks
fn encode_section<'a>(tracks: &[ManyTrack<'_>], focus: &Focus) -> Option<Element<'a, Message>> {
    let audio: Option<Vec<encode::Encoded<'_>>> = (tracks.iter())
        .map(|of| Some((of.audio()?, of.intents().and_then(Intents::audio_encode))))
        .collect();

    Some(encode::view(tracks.first()?.track, &audio?, focus))
}

/// The sections of `tracks`, which are video tracks, and what every job
/// decodes on and encodes on
fn video_sections<'a>(
    tracks: &[ManyTrack<'_>],
    typed: &Typed<'a>,
    picks: PickFacts<'_>,
    focus: &Focus,
) -> (Vec<Element<'a, Message>>, Option<Element<'a, Message>>) {
    let PickFacts {
        decode_on,
        encode_on,
        saved_sets,
    } = picks;
    let encodable = tracks.iter();
    let encodable = encodable.filter(|of| takes_encode(of.track, of.context));
    let encodable: Vec<ManyTrack<'_>> = encodable.cloned().collect();
    let encode = video_encode_section(&encodable, typed.line, encode_on, saved_sets, focus);

    let encodes: Vec<Option<VideoEncode>> = (encodable.iter())
        .map(|of| of.intents().and_then(Intents::video_encode))
        .collect();
    let encodes: Vec<Option<&VideoEncode>> = encodes.iter().map(Option::as_ref).collect();
    let encode_on = encodable
        .first()
        .map(|first| encode_on_picker(focus, first.track, &encodes, encode_on));
    let pickers = column![decode_on_picker(focus, FocusArea::Right, decode_on)]
        .push(encode_on)
        .spacing(8);

    let sections = (encode.into_iter())
        .chain(dolby_vision_section(tracks, typed.dolby_vision, focus))
        .chain(hdr10plus_section(tracks, typed.hdr10plus, focus));

    (sections.collect(), Some(panel(section(pickers, true))))
}

/// The encode of `tracks`, video tracks that take one. `None` without any
fn video_encode_section<'a>(
    tracks: &[ManyTrack<'_>],
    line: Option<&'a LineField>,
    encode_on: EncodeOnFacts<'_>,
    saved_sets: &SavedSets,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let first = tracks.first()?.track;
    let encoded: Option<Vec<video_encode::Encoded<'_>>> = (tracks.iter())
        .map(|of| Some((of.video()?, of.intents().and_then(Intents::video_encode))))
        .collect();
    let encoded = encoded?;

    let encodes: Vec<_> = encoded.iter().map(|(_, encode)| encode.as_ref()).collect();
    let encoder = alike(encodes.iter().map(|encode| Some(encode.as_ref()?.encoder)));
    let device = encoder
        .flatten()
        .and_then(|encoder| picked_device(encode_on, encoder));
    let expert = line.map(|field| video_encode::ExpertFacts {
        line: ShownLine {
            field,
            standing: standing_of_all(field, tracks),
        },
        saved_sets,
        // it shows one line
        has_page: !field.differs(),
    });
    let pictures = tracks.iter().zip(&encoded).map(|(of, (source, encode))| {
        Some(video_encode::Cropped {
            source,
            crop: encode.as_ref()?.crop,
            detection: of.crop_detection,
            file: of.file.clone(),
        })
    });
    let pictures: Option<Vec<_>> = pictures.collect();
    let crop = pictures.map_or_else(Vec::new, |pictures| {
        video_encode::crop_controls(first, &pictures, focus)
    });

    Some(video_encode::view(
        first, &encoded, device, crop, expert, focus,
    ))
}

/// How the line in `field` stands with the files that have it. A refusal in
/// one file comes before a trial that runs in another, and that before what
/// an encoder said. What is not said of every file names its files
pub(crate) fn standing_of_all(field: &LineField, tracks: &[ManyTrack<'_>]) -> LineStanding {
    let standings = (tracks.iter()).map(|of| (of, field.standing(of.track, of.line_trial)));
    let (mut refused, mut noted) = (Vec::new(), Vec::new());
    let mut trying = false;
    for (of, standing) in standings {
        match standing {
            LineStanding::Quiet => {}
            LineStanding::Trying => trying = true,
            // it is of the text itself, which the files share
            LineStanding::Refused(problems) => return LineStanding::Refused(problems),
            LineStanding::RefusedByEncoder(refusal) => refused.push((refusal, of.file.as_str())),
            LineStanding::Noted(notes) => {
                noted.extend(notes.into_iter().map(|note| (note, of.file.as_str())));
            }
        }
    }

    if !refused.is_empty() {
        return LineStanding::RefusedByEncoder(said_of(refused, tracks.len()).join("\n"));
    }
    match (trying, noted.is_empty()) {
        (true, _) => LineStanding::Trying,
        (false, true) => LineStanding::Quiet,
        (false, false) => LineStanding::Noted(said_of(noted, tracks.len())),
    }
}

/// Each line of `said` once, with the file it is said of, or how many they
/// are. A line of each of `all` tracks stands alone
pub(super) fn said_of(said: Vec<(String, &str)>, all: usize) -> Vec<String> {
    let mut lines: Vec<(String, Vec<&str>)> = Vec::new();
    for (line, file) in said {
        match lines.iter_mut().find(|(of, _)| *of == line) {
            Some((_, files)) => files.push(file),
            None => lines.push((line, vec![file])),
        }
    }

    (lines.into_iter())
        .map(|(line, files)| match files[..] {
            _ if files.len() == all => line,
            [only] => format!("{line} · {only}"),
            _ => format!("{line} · {} files", files.len()),
        })
        .collect()
}
