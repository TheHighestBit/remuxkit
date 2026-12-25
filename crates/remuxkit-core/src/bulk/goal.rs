use std::borrow::Cow;

use super::reasons::{Blocker, Refused, WhyNot, WhyNothing};
use crate::ops::probe_as_the_job_reads;
use crate::plan::PlanContext;
use crate::probe::{ContainerInfo, DvProfile, Enhancement, MediaInfo, RpuInfo, VideoTrack};
use crate::spec::{
    ActiveArea, Destination, DolbyVision, DvTarget, Intents, PeakSource, RemuxSpec, RpuSource,
    SpecError, TrackRef, TrackTransform, VideoIntents, bakes_fel, carries_rpu, has_dolby_vision,
    has_hdr10plus, ipt_picture, is_hlg, is_pq, output_codec, rpus_without_record, starting_rpu,
    webm_rules_out, written_stream_targets,
};

const P8_1: DvProfile = DvProfile::P8 { compat_id: 1 };

/// What a bulk edit makes of the Dolby Vision in each of its files
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DvGoal {
    pub target: DvTarget,
    /// The peak of the P8.1 made for a track with HDR10+ and no Dolby
    /// Vision. `None` leaves such a track as it is. Only P8.1 is made
    pub from_hdr10plus: Option<PeakSource>,
    /// The peak of the P8.1 made for an HDR10 track by measuring its whole
    /// picture. `None` leaves such a track as it is
    pub by_measuring: Option<PeakSource>,
}

impl DvGoal {
    /// `target` for the tracks with Dolby Vision, and none made for the
    /// others
    pub fn of(target: DvTarget) -> DvGoal {
        DvGoal {
            target,
            from_hdr10plus: None,
            by_measuring: None,
        }
    }
}

/// What a goal comes to for one track
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DvOutcome {
    /// The track's Dolby Vision intent. Validation takes it
    Set(DolbyVision),
    /// Nothing to do, and why
    Nothing(WhyNothing),
    /// The goal is not met, which the review warns of
    Unmet(WhyNot),
}

/// What `goal` comes to for `track`, a kept video track of `spec`. The spec
/// holds the track's encode and says what the output is. The source and the
/// target are the goal's. The track's other Dolby Vision edits stay. A job
/// in place counts as one that writes a new file of the same name, since a
/// conversion needs one
pub fn toward(
    goal: &DvGoal,
    track: TrackRef,
    spec: &RemuxSpec,
    context: &PlanContext,
) -> DvOutcome {
    let job = written_anew(spec);
    let probe = probe_as_the_job_reads(&job, context, track, job.transform(track));
    let Some(subject) = Subject::of(track, &job, context, probe.as_deref()) else {
        return DvOutcome::Nothing(WhyNothing::NoDolbyVision);
    };

    let has_its_own = has_dolby_vision(subject.video);
    match goal.target {
        DvTarget::Profile81 if !has_its_own => subject.made(goal),
        _ if !has_its_own => DvOutcome::Nothing(WhyNothing::NoDolbyVision),
        DvTarget::Removed => subject.removed(),
        _ if subject.has_a_record_alone() => subject.unmet(Refused::Conversion, Blocker::NoRpus),
        DvTarget::Profile81 => subject.converted_to_81(),
        DvTarget::Keep => subject.kept(),
        target => subject.converted_where_offered(target),
    }
}

/// The Dolby Vision intent of `track` where a goal has nothing to do, or is
/// not met. It is the track's own RPUs with the other edits the track has. A
/// track set to lose its P8.1 alone is put back to it. `None` without such
/// an edit, and where the job refuses it
pub fn left_with(track: TrackRef, spec: &RemuxSpec, context: &PlanContext) -> Option<DolbyVision> {
    let job = written_anew(spec);
    let probe = probe_as_the_job_reads(&job, context, track, job.transform(track));
    let subject = Subject::of(track, &job, context, probe.as_deref())?;
    let own = subject.own_rpus(DvTarget::Keep);

    (own.has_edit() && subject.blocker(&own).is_none()).then_some(own)
}

/// Whether the active area and the level 6 of the RPUs that the output of
/// `track` holds can be edited. It is `false` for an output without RPUs
pub fn takes_rpu_edits(track: TrackRef, spec: &RemuxSpec, context: &PlanContext) -> bool {
    let job = written_anew(spec);
    let probe = probe_as_the_job_reads(&job, context, track, job.transform(track));
    let Some(subject) = Subject::of(track, &job, context, probe.as_deref()) else {
        return false;
    };
    let set = subject.set.and_then(|set| set.dolby_vision.clone());
    let set = set.unwrap_or_default();
    let edited = DolbyVision {
        active_area: Some(ActiveArea::Crop),
        level6: None,
        cm_version: None,
        ..set
    };

    edited.target != DvTarget::Removed && subject.blocker(&edited).is_none()
}

/// `spec` with a new file in place of an edit in place
fn written_anew(spec: &RemuxSpec) -> Cow<'_, RemuxSpec> {
    if !spec.in_place() {
        return Cow::Borrowed(spec);
    }

    Cow::Owned(RemuxSpec {
        destination: Destination::new_file(spec.target()),
        ..spec.clone()
    })
}

/// A video track, and the job it is in
struct Subject<'a> {
    track: TrackRef,
    job: &'a RemuxSpec,
    context: &'a PlanContext,
    container: &'a ContainerInfo,
    video: &'a VideoTrack,
    /// The track's intents, the ones the goal replaces included
    set: Option<&'a VideoIntents>,
}

impl<'a> Subject<'a> {
    /// `track` of `job`, whose file is read as `probe`. `None` when it is no
    /// video track
    fn of(
        track: TrackRef,
        job: &'a RemuxSpec,
        context: &'a PlanContext,
        probe: Option<&'a MediaInfo>,
    ) -> Option<Subject<'a>> {
        let probe = probe?;

        Some(Subject {
            track,
            job,
            context,
            container: &probe.container,
            video: probe.video(track.id)?,
            set: job.transform(track).and_then(Intents::video),
        })
    }

    /// P8.1 made for the track, which has no Dolby Vision, where `goal` asks
    /// for it. What keeps it from being made is said with the track's format
    fn made(&self, goal: &DvGoal) -> DvOutcome {
        let hdr10plus = has_hdr10plus(self.video);
        if !hdr10plus && !is_pq(self.video) {
            return DvOutcome::Nothing(WhyNothing::NoDolbyVision);
        }
        let left = |blocker| match hdr10plus {
            true => DvOutcome::Nothing(WhyNothing::Hdr10Plus(blocker)),
            false => DvOutcome::Nothing(WhyNothing::Hdr10(blocker)),
        };

        let from_hdr10plus = |peak| RpuSource::Hdr10Plus { peak, file: None };
        let by_measuring = |peak| RpuSource::MeasuredHdr10Plus { peak };
        let source = match hdr10plus {
            true => goal.from_hdr10plus.map(from_hdr10plus),
            false => goal.by_measuring.map(by_measuring),
        };
        let Some(source) = source else {
            return left(None);
        };

        let made = DolbyVision {
            source,
            target: DvTarget::Keep,
            ..(self.set.and_then(|set| set.dolby_vision.clone())).unwrap_or_default()
        };
        match self.blocker(&made) {
            None => DvOutcome::Set(made),
            blocker => left(blocker),
        }
    }

    fn removed(&self) -> DvOutcome {
        let removal = DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        };

        match self.blocker(&removal) {
            None => DvOutcome::Set(removal),
            Some(_) if self.lost_in_the_encode() => DvOutcome::Nothing(WhyNothing::LeftOutByEncode),
            Some(blocker) => self.unmet(Refused::Removal, blocker),
        }
    }

    fn converted_to_81(&self) -> DvOutcome {
        let video = self.video;
        if let Some(profile) = ipt_picture(video) {
            return self.cannot_become(profile, DvTarget::Profile81);
        }

        let (rpu, profile) = self.own();
        let is_81 = profile.map(DvProfile::said_by_rpus) == Some(P8_1);
        let of_8_1 = rpu.is_some_and(|rpu| rpu.profile == 8) && is_pq(video);
        match profile {
            Some(profile) if is_81 && video.dovi.is_some() => self.already(profile),
            Some(profile) if is_hlg(video) => self.cannot_become(profile, DvTarget::Profile81),
            Some(_) if rpus_without_record(video) && of_8_1 => self.kept(),
            // RPUs that no record names and that were not read may be P7
            Some(DvProfile::P7) | None => self.converted(DvTarget::Profile81),
            Some(profile) => self.cannot_become(profile, DvTarget::Profile81),
        }
    }

    /// Any other target goes to the tracks whose own RPUs offer it. A track
    /// whose record says the target has it already
    fn converted_where_offered(&self, target: DvTarget) -> DvOutcome {
        // a bake writes the picture that P8.1 is of, and no other
        let encode = self.set.and_then(|set| set.encode.as_ref());
        let bakes = encode.is_some_and(|encode| bakes_fel(encode, self.video, self.container));
        if bakes && target == DvTarget::Profile81Mapped {
            return self.converted_to_81();
        }

        let (rpu, profile) = self.own();
        let (Some(rpu), Some(profile)) = (rpu, profile) else {
            return self.converted(target);
        };

        let recorded = self.video.dovi.is_some();
        let has_it = match target {
            DvTarget::Mel => rpu.enhancement == Some(Enhancement::Mel),
            DvTarget::Profile81Mapped => profile.said_by_rpus() == P8_1 && rpu.mapped,
            _ => target.rpu_profile(profile) == Some(profile.said_by_rpus()),
        };
        // an encode writes one layer
        if target == DvTarget::Mel && profile == DvProfile::P7 && encode.is_some() {
            let refused = match has_it {
                true => Refused::Keeping,
                false => Refused::Conversion,
            };
            return self.unmet(refused, Blocker::EncodeOfTwoLayers);
        }
        if recorded && has_it {
            return self.already(profile);
        }

        let codec = output_codec(self.video, encode);
        let files = &self.context.files;
        let offered = written_stream_targets(self.video, &RpuSource::Track, files, codec);
        match offered.contains(&target) {
            true => self.converted(target),
            false => self.cannot_become(profile, target),
        }
    }

    /// The track is what the goal asks for. It stays so unless the output
    /// loses its RPUs
    fn already(&self, profile: DvProfile) -> DvOutcome {
        let into_webm = self.job.keeps_in_webm(self.track);

        if webm_rules_out(DvTarget::Keep, self.video, self.set, into_webm) {
            self.unmet(Refused::Keeping, Blocker::Webm)
        } else if self.lost_in_the_encode() {
            self.unmet(Refused::Keeping, Blocker::Encode)
        } else {
            DvOutcome::Nothing(WhyNothing::Already(profile))
        }
    }

    fn converted(&self, target: DvTarget) -> DvOutcome {
        let conversion = self.own_rpus(target);

        match self.blocker(&conversion) {
            None => DvOutcome::Set(conversion),
            Some(blocker) => self.unmet(Refused::Conversion, blocker),
        }
    }

    /// The track's own RPUs as they are. The output gains the record where
    /// the file has none. A player shows no Dolby Vision without one
    fn kept(&self) -> DvOutcome {
        let kept = self.own_rpus(DvTarget::Keep);

        match (self.blocker(&kept), self.own()) {
            (None, _) => DvOutcome::Set(kept),
            // the file has its record, or the output takes none
            (Some(Blocker::Other(SpecError::DolbyVisionChangesNothing { .. })), (_, Some(own))) => {
                DvOutcome::Nothing(WhyNothing::Already(own))
            }
            (Some(blocker), _) => self.unmet(Refused::Keeping, blocker),
        }
    }

    /// Whether a record names Dolby Vision with no RPUs behind it
    fn has_a_record_alone(&self) -> bool {
        let video = self.video;
        let first_frame_has_rpu = video.bitstream.as_ref().is_some_and(|b| b.dv_rpu);

        video.dovi.is_some() && video.rpu.is_none() && !first_frame_has_rpu
    }

    /// The track's first RPU and its profile, where they are known
    fn own(&self) -> (Option<RpuInfo>, Option<DvProfile>) {
        starting_rpu(&DolbyVision::default(), self.video, &self.context.files)
    }

    /// The track's own RPUs made `target`, with the edits the track has. The
    /// edit of the CM version applies to CM v4.0 alone, so it goes where it
    /// was made for other RPUs
    fn own_rpus(&self, target: DvTarget) -> DolbyVision {
        let edits = self.set.and_then(|set| set.dolby_vision.clone());
        let cm_v4 = self.video.rpu.is_none_or(|rpu| rpu.dm_version == 2);

        DolbyVision {
            source: RpuSource::Track,
            target,
            cm_version: (edits.as_ref()).and_then(|edits| edits.cm_version.filter(|_| cm_v4)),
            ..edits.unwrap_or_default()
        }
    }

    /// What validation has against `wanted` for the track. A refusal of the
    /// track's encode alone is not held against it. Nor is a number that was
    /// typed for its RPUs: that is the plan's to refuse, until it is put
    /// right
    fn blocker(&self, wanted: &DolbyVision) -> Option<Blocker> {
        let mut refused = self.refused(Some(wanted));
        refused.retain(|error| match error {
            SpecError::ActiveAreaExceedsFrame { .. } => false,
            SpecError::GeneratedLevel6WithoutPeak { .. } => wanted.level6.is_none(),
            _ => true,
        });
        if let Some(blocker) = refused.iter().find_map(Blocker::of) {
            return Some(blocker);
        }
        if refused.is_empty() {
            return None;
        }

        let of_the_encode = self.refused(None);
        (refused.into_iter())
            .find(|error| !of_the_encode.contains(error))
            .map(Blocker::Other)
    }

    /// What validation refuses of the transforms once the track has its
    /// encode and `dolby_vision` alone
    fn refused(&self, dolby_vision: Option<&DolbyVision>) -> Vec<SpecError> {
        let set = VideoIntents {
            encode: self.set.and_then(|set| set.encode.clone()),
            dolby_vision: dolby_vision.cloned(),
            hdr10plus: None,
        };
        let mut job = self.job.clone();
        job.transforms.retain(|t| t.track != self.track);
        if set != VideoIntents::default() {
            job.transforms.push(TrackTransform {
                track: self.track,
                intents: Intents::Video(set),
            });
        }

        job.transform_errors(self.context)
    }

    /// Whether the track has an encode that leaves its own RPUs out
    fn lost_in_the_encode(&self) -> bool {
        let into_webm = self.job.keeps_in_webm(self.track);
        let encode = self.set.and_then(|set| set.encode.clone());

        encode.is_some_and(|encode| {
            let alone = VideoIntents {
                encode: Some(encode),
                ..VideoIntents::default()
            };
            !carries_rpu(self.video, Some(&alone), self.container, into_webm)
        })
    }

    fn cannot_become(&self, from: DvProfile, target: DvTarget) -> DvOutcome {
        let encode = self.set.and_then(|set| set.encode.as_ref());

        DvOutcome::Nothing(WhyNothing::CannotBecome {
            from,
            target: target.name_in(output_codec(self.video, encode)),
        })
    }

    fn unmet(&self, refused: Refused, blocker: Blocker) -> DvOutcome {
        DvOutcome::Unmet(WhyNot {
            profile: self.own().1,
            refused,
            blocker,
        })
    }
}
