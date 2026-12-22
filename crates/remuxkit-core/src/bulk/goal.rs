use std::borrow::Cow;

use super::reasons::{Blocker, Refused, WhyNot, WhyNothing};
use crate::ops::probe_as_the_job_reads;
use crate::plan::PlanContext;
use crate::probe::{ContainerInfo, DvProfile, VideoTrack};
use crate::spec::{
    Destination, DolbyVision, DvTarget, Intents, PeakSource, RemuxSpec, RpuSource, SpecError,
    TrackRef, TrackTransform, VideoIntents, carries_rpu, has_dolby_vision, has_hdr10plus,
    ipt_picture, is_hlg, is_pq, output_codec, rpus_without_record, starting_rpu, webm_rules_out,
};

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
    let video = (probe.as_deref()).and_then(|probe| Some((probe.video(track.id)?, probe)));
    let Some((video, probe)) = video else {
        return DvOutcome::Nothing(WhyNothing::NoDolbyVision);
    };

    let subject = Subject {
        track,
        job: &job,
        context,
        container: &probe.container,
        video,
        set: job.transform(track).and_then(Intents::video),
    };
    match goal.target {
        DvTarget::Profile81 if !has_dolby_vision(video) => subject.made(goal),
        _ if !has_dolby_vision(video) => DvOutcome::Nothing(WhyNothing::NoDolbyVision),
        DvTarget::Removed => subject.removed(),
        DvTarget::Profile81 => subject.converted_to_81(),
        _ => DvOutcome::Nothing(WhyNothing::NoDolbyVision),
    }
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

impl Subject<'_> {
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
        let first_frame_has_rpu = video.bitstream.as_ref().is_some_and(|b| b.dv_rpu);
        if video.dovi.is_some() && video.rpu.is_none() && !first_frame_has_rpu {
            return self.unmet(Refused::Conversion, Blocker::NoRpus);
        }
        if let Some(profile) = ipt_picture(video) {
            return self.cannot_become(profile, DvTarget::Profile81);
        }

        let files = &self.context.files;
        let (rpu, profile) = starting_rpu(&DolbyVision::default(), video, files);
        let is_81 = profile.map(DvProfile::said_by_rpus) == Some(DvProfile::P8 { compat_id: 1 });
        if let Some(profile) = profile.filter(|_| is_81 && video.dovi.is_some()) {
            let into_webm = self.job.keeps_in_webm(self.track);
            return if webm_rules_out(DvTarget::Keep, video, self.set, into_webm) {
                self.unmet(Refused::Keeping, Blocker::Webm)
            } else if self.lost_in_the_encode() {
                self.unmet(Refused::Keeping, Blocker::Encode)
            } else {
                DvOutcome::Nothing(WhyNothing::Already(profile))
            };
        }

        match profile {
            Some(profile) if is_hlg(video) => self.cannot_become(profile, DvTarget::Profile81),
            Some(profile)
                if rpus_without_record(video)
                    && is_pq(video)
                    && rpu.is_some_and(|rpu| rpu.profile == 8) =>
            {
                self.recorded_as(profile)
            }
            // RPUs that no record names and that were not read may be P7
            Some(DvProfile::P7) | None => {
                let conversion = self.own_rpus(DvTarget::Profile81);

                match self.blocker(&conversion) {
                    None => DvOutcome::Set(conversion),
                    Some(blocker) => self.unmet(Refused::Conversion, blocker),
                }
            }
            Some(profile) => self.cannot_become(profile, DvTarget::Profile81),
        }
    }

    /// The RPUs of `profile` kept, so that the output gains the record the
    /// file lacks. A player shows no Dolby Vision without one
    fn recorded_as(&self, profile: DvProfile) -> DvOutcome {
        let kept = self.own_rpus(DvTarget::Keep);

        match self.blocker(&kept) {
            None => DvOutcome::Set(kept),
            // only a Matroska file gains a record
            Some(Blocker::Other(SpecError::DolbyVisionChangesNothing { .. })) => {
                DvOutcome::Nothing(WhyNothing::Already(profile))
            }
            Some(blocker) => self.unmet(Refused::Keeping, blocker),
        }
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
    /// track's encode alone is not held against it
    fn blocker(&self, wanted: &DolbyVision) -> Option<Blocker> {
        let refused = self.refused(Some(wanted));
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
        let files = &self.context.files;
        let (_, profile) = starting_rpu(&DolbyVision::default(), self.video, files);

        DvOutcome::Unmet(WhyNot {
            profile,
            refused,
            blocker,
        })
    }
}
