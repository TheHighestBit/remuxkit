//! Many shapes of job over made probes of every kind of file, each through
//! validate and the plan. A job that validate passes and that writes a new
//! file is written by remuxkit's muxer: it compiles into steps, one of which
//! is the mux

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::graph::anchor;
use super::made_probes_tests::kinds;
use super::{NewFileWriter, Step, as_the_mux_feeds, compile, new_file_writer};
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, TrackKind};
use crate::spec::{
    AttachmentSelection, AudioCodec, AudioEncode, AudioIntents, ChapterPlan, Destination,
    DolbyVision, DvTarget, Edit, Extraction, FelUse, Hdr10Plus, Intents, RemuxSpec,
    SubtitleIntents, TrackRef, TrackSelection, TrackSync, TrackTransform, VideoEncode,
    VideoIntents,
};
use crate::testing::{nvenc_encode, plan_context, svt_av1_encode, x265_encode};

/// A change of a job. `usize` is the source it changes
#[derive(Debug, Clone, Copy, PartialEq)]
enum Change {
    Plain,
    DropSource(usize),
    KeepFirstOnly,
    DropFirst,
    DropLast,
    DropKind(usize, TrackKind),
    Shift(usize, TrackKind, i64),
    Stretch(usize),
    Flac(usize),
    Aac(usize),
    FlacAll,
    FlacAndShift(usize),
    Derived(usize, bool, bool),
    X265(usize),
    SvtAv1(usize),
    Nvenc(usize),
    Bake(usize),
    BaseLayer(usize),
    DolbyVision(usize, u8),
    DropHdr10Plus(usize),
    Measure(usize),
    ExtractTrack(usize, TrackKind, bool),
    ExtractRpu(usize, bool),
    ExtractHdr10Plus(usize, bool),
    ExtractOnlyFlac(usize),
    ExtractOnlyX265(usize),
    ExtractKeptFlac(usize),
    ExtractKeptX265(usize),
    Webm,
    InPlace,
    Untouched,
    Names,
    NoChapters,
    UnknownTrack,
    UnknownSource,
    KeptTwice,
    DropAttachments,
    Attach,
}

impl Change {
    /// Whether the change asks for an encode
    fn encodes(self) -> bool {
        matches!(
            self,
            Change::Flac(_)
                | Change::Aac(_)
                | Change::FlacAll
                | Change::FlacAndShift(_)
                | Change::Derived(_, true, _)
                | Change::X265(_)
                | Change::SvtAv1(_)
                | Change::Nvenc(_)
                | Change::Bake(_)
                | Change::BaseLayer(_)
                | Change::ExtractOnlyFlac(_)
                | Change::ExtractOnlyX265(_)
                | Change::ExtractKeptFlac(_)
                | Change::ExtractKeptX265(_)
        )
    }
}

fn first_of(probes: &[MediaInfo], source: usize, kind: TrackKind) -> Option<TrackRef> {
    let probe = probes.get(source)?;
    let track = probe
        .tracks
        .iter()
        .find(|track| track.kind() == Some(kind))?;

    Some(TrackRef::new(source, u64::from(track.common()?.index)))
}

fn last_of(probes: &[MediaInfo], source: usize, kind: TrackKind) -> Option<TrackRef> {
    let probe = probes.get(source)?;
    let mut tracks = probe.tracks.iter().rev();
    let track = tracks.find(|track| track.kind() == Some(kind))?;

    Some(TrackRef::new(source, u64::from(track.common()?.index)))
}

fn flac() -> AudioEncode {
    AudioEncode {
        codec: AudioCodec::Flac,
        bitrate_kbps: None,
        downmix: None,
    }
}

fn audio_intents(spec: &mut RemuxSpec, track: TrackRef) -> &mut AudioIntents {
    if !spec.transforms.iter().any(|t| t.track == track) {
        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                sync: None,
                encode: None,
            }),
        });
    }
    let transform = spec.transforms.iter_mut().find(|t| t.track == track);
    match &mut transform.unwrap().intents {
        Intents::Audio(set) => set,
        _ => unreachable!(),
    }
}

fn video_intents(spec: &mut RemuxSpec, track: TrackRef) -> &mut VideoIntents {
    if !spec.transforms.iter().any(|t| t.track == track) {
        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: None,
                hdr10plus: None,
                encode: None,
            }),
        });
    }
    let transform = spec.transforms.iter_mut().find(|t| t.track == track);
    match &mut transform.unwrap().intents {
        Intents::Video(set) => set,
        _ => unreachable!(),
    }
}

fn shift(spec: &mut RemuxSpec, track: TrackRef, kind: TrackKind, sync: TrackSync) {
    match kind {
        TrackKind::Audio => audio_intents(spec, track).sync = Some(sync),
        TrackKind::Subtitle => {
            spec.transforms.retain(|t| t.track != track);
            spec.transforms.push(TrackTransform {
                track,
                intents: Intents::Subtitle(SubtitleIntents { sync: Some(sync) }),
            });
        }
        TrackKind::Video => {}
    }
}

fn drop_track(spec: &mut RemuxSpec, track: TrackRef) {
    spec.tracks.retain(|t| t.track_ref() != track);
}

/// The name of a file that holds the track of `codec` as it is
fn extension_of(codec: &str) -> &'static str {
    match codec {
        "hevc" => "hevc",
        "h264" => "h264",
        "av1" => "ivf",
        "ac3" => "ac3",
        "eac3" => "eac3",
        "truehd" => "thd",
        "dts" => "dts",
        "aac" => "aac",
        "flac" => "flac",
        "opus" => "opus",
        "mp3" => "mp3",
        "subrip" => "srt",
        "ass" => "ass",
        "hdmv_pgs_subtitle" => "sup",
        _ => "bin",
    }
}

/// Applies `change` to `spec`. Whether it applied
fn apply(spec: &mut RemuxSpec, probes: &[MediaInfo], change: Change, nth: usize) -> bool {
    use TrackKind::{Audio, Subtitle, Video};

    match change {
        Change::Plain => {}
        Change::DropSource(source) => {
            if source >= probes.len() {
                return false;
            }
            spec.tracks.retain(|t| t.source != source);
        }
        Change::KeepFirstOnly => spec.tracks.truncate(1),
        Change::DropFirst => {
            if spec.tracks.is_empty() {
                return false;
            }
            spec.tracks.remove(0);
        }
        Change::DropLast => {
            if spec.tracks.pop().is_none() {
                return false;
            }
        }
        Change::DropKind(source, kind) => {
            let before = spec.tracks.len();
            spec.tracks.retain(|t| t.source != source || t.kind != kind);
            if spec.tracks.len() == before {
                return false;
            }
        }
        Change::Shift(source, kind, millis) => {
            let Some(track) = first_of(probes, source, kind) else {
                return false;
            };
            let sync = TrackSync {
                shift_ms: millis,
                stretch: None,
            };
            shift(spec, track, kind, sync);
        }
        Change::Stretch(source) => {
            let Some(track) = first_of(probes, source, Subtitle) else {
                return false;
            };
            let sync = TrackSync {
                shift_ms: 0,
                stretch: Some(crate::probe::Rational { num: 25, den: 24 }),
            };
            shift(spec, track, Subtitle, sync);
        }
        Change::Flac(source) => {
            let Some(track) = first_of(probes, source, Audio) else {
                return false;
            };
            audio_intents(spec, track).encode = Some(flac());
        }
        Change::Aac(source) => {
            let Some(track) = last_of(probes, source, Audio) else {
                return false;
            };
            audio_intents(spec, track).encode = Some(AudioEncode {
                codec: AudioCodec::Aac,
                bitrate_kbps: Some(128),
                downmix: None,
            });
        }
        Change::FlacAll => {
            let kept: Vec<TrackRef> = (spec.tracks.iter())
                .filter(|t| t.kind == Audio)
                .map(TrackSelection::track_ref)
                .collect();
            if kept.is_empty() {
                return false;
            }
            for track in kept {
                audio_intents(spec, track).encode = Some(flac());
            }
        }
        Change::FlacAndShift(source) => {
            let Some(track) = first_of(probes, source, Audio) else {
                return false;
            };
            let set = audio_intents(spec, track);
            set.encode = Some(flac());
            set.sync = Some(TrackSync {
                shift_ms: 250,
                stretch: None,
            });
        }
        Change::Derived(source, encoded, drops_base) => {
            let Some(base) = first_of(probes, source, Audio) else {
                return false;
            };
            let derived = base.nth_derived(1);
            if spec.keep_derived(derived, probes).is_err() {
                return false;
            }
            if encoded {
                audio_intents(spec, derived).encode = Some(flac());
            }
            if drops_base {
                drop_track(spec, base);
            }
        }
        Change::X265(source)
        | Change::SvtAv1(source)
        | Change::Nvenc(source)
        | Change::Bake(source)
        | Change::BaseLayer(source) => {
            let Some(track) = first_of(probes, source, Video) else {
                return false;
            };
            let encode = match change {
                Change::X265(_) => x265_encode(),
                Change::SvtAv1(_) => svt_av1_encode(),
                Change::Nvenc(_) => nvenc_encode(),
                Change::Bake(_) => VideoEncode {
                    fel: Some(FelUse::Composed),
                    ..x265_encode()
                },
                _ => VideoEncode {
                    fel: Some(FelUse::BaseLayer),
                    ..x265_encode()
                },
            };
            video_intents(spec, track).encode = Some(encode);
        }
        Change::DolbyVision(source, target) => {
            let Some(track) = first_of(probes, source, Video) else {
                return false;
            };
            let target = match target {
                0 => DvTarget::Profile81,
                1 => DvTarget::Removed,
                2 => DvTarget::Mel,
                _ => DvTarget::Keep,
            };
            video_intents(spec, track).dolby_vision = Some(DolbyVision {
                target,
                ..DolbyVision::default()
            });
        }
        Change::DropHdr10Plus(source) => {
            let Some(track) = first_of(probes, source, Video) else {
                return false;
            };
            video_intents(spec, track).hdr10plus = Some(Hdr10Plus::Drop);
        }
        Change::Measure(source) => {
            let Some(track) = first_of(probes, source, Video) else {
                return false;
            };
            video_intents(spec, track).hdr10plus = Some(Hdr10Plus::Measured);
        }
        Change::ExtractTrack(source, kind, kept) => {
            let Some(track) = last_of(probes, source, kind) else {
                return false;
            };
            let codec = probes[source].track(track.id).map(|(_, c)| c.codec.clone());
            let extension = extension_of(codec.as_deref().unwrap_or_default());
            spec.extracts
                .push(Extraction::track(track, format!("ex{nth}.{extension}")));
            if !kept {
                drop_track(spec, track);
            }
        }
        Change::ExtractRpu(source, kept) => {
            let Some(track) = first_of(probes, source, Video) else {
                return false;
            };
            spec.extracts
                .push(Extraction::rpu(track, format!("ex{nth}.rpu.bin")));
            if !kept {
                drop_track(spec, track);
            }
        }
        Change::ExtractHdr10Plus(source, kept) => {
            let Some(track) = first_of(probes, source, Video) else {
                return false;
            };
            spec.extracts
                .push(Extraction::hdr10plus(track, format!("ex{nth}.json")));
            if !kept {
                drop_track(spec, track);
            }
        }
        Change::ExtractOnlyFlac(source) | Change::ExtractKeptFlac(source) => {
            let Some(track) = last_of(probes, source, Audio) else {
                return false;
            };
            audio_intents(spec, track).encode = Some(flac());
            spec.extracts
                .push(Extraction::track(track, format!("ex{nth}.flac")));
            if matches!(change, Change::ExtractOnlyFlac(_)) {
                drop_track(spec, track);
            }
        }
        Change::ExtractOnlyX265(source) | Change::ExtractKeptX265(source) => {
            let Some(track) = first_of(probes, source, Video) else {
                return false;
            };
            video_intents(spec, track).encode = Some(x265_encode());
            spec.extracts
                .push(Extraction::track(track, format!("ex{nth}.hevc")));
            if matches!(change, Change::ExtractOnlyX265(_)) {
                drop_track(spec, track);
            }
        }
        Change::Webm => spec.destination = Destination::new_file("out.webm"),
        Change::InPlace => spec.destination = Destination::InPlace,
        Change::Untouched => spec.destination = Destination::Untouched,
        Change::Names => {
            spec.title = Edit::Set("a title".to_owned());
            for (n, track) in spec.tracks.iter_mut().enumerate() {
                track.name = Edit::Set(format!("name {n}"));
                track.default = Some(n == 0);
                track.language = Some("est".to_owned());
            }
        }
        Change::NoChapters => spec.chapters = ChapterPlan::Drop,
        Change::UnknownTrack => {
            let Some(mut selection) = spec.tracks.first().cloned() else {
                return false;
            };
            selection.id = 99;
            selection.uid = None;
            spec.tracks.push(selection);
        }
        Change::UnknownSource => {
            let Some(mut selection) = spec.tracks.first().cloned() else {
                return false;
            };
            selection.source = 7;
            spec.tracks.push(selection);
        }
        Change::KeptTwice => {
            let Some(selection) = spec.tracks.first().cloned() else {
                return false;
            };
            spec.tracks.push(selection);
        }
        Change::DropAttachments => {
            if spec.attachments.is_empty() {
                return false;
            }
            spec.attachments.clear();
        }
        Change::Attach => spec.attachments.push(AttachmentSelection::Attach {
            path: "notes.txt".into(),
            name: None,
        }),
    }

    true
}

/// Every change of a job of `sources` files
fn changes(sources: usize) -> Vec<Change> {
    use TrackKind::{Audio, Subtitle, Video};

    let mut all = vec![
        Change::Plain,
        Change::KeepFirstOnly,
        Change::DropFirst,
        Change::DropLast,
        Change::FlacAll,
        Change::Webm,
        Change::InPlace,
        Change::Untouched,
        Change::Names,
        Change::NoChapters,
        Change::UnknownTrack,
        Change::UnknownSource,
        Change::KeptTwice,
        Change::DropAttachments,
        Change::Attach,
    ];
    for source in 0..sources {
        all.push(Change::DropSource(source));
        for kind in [Video, Audio, Subtitle] {
            all.push(Change::DropKind(source, kind));
            all.push(Change::ExtractTrack(source, kind, true));
            all.push(Change::ExtractTrack(source, kind, false));
        }
        all.push(Change::Shift(source, Audio, 120));
        all.push(Change::Shift(source, Audio, -120));
        all.push(Change::Shift(source, Subtitle, 500));
        all.push(Change::Stretch(source));
        all.push(Change::Flac(source));
        all.push(Change::Aac(source));
        all.push(Change::FlacAndShift(source));
        all.push(Change::Derived(source, true, false));
        all.push(Change::Derived(source, true, true));
        all.push(Change::Derived(source, false, false));
        all.push(Change::X265(source));
        all.push(Change::SvtAv1(source));
        all.push(Change::Nvenc(source));
        all.push(Change::Bake(source));
        all.push(Change::BaseLayer(source));
        for target in 0..4 {
            all.push(Change::DolbyVision(source, target));
        }
        all.push(Change::DropHdr10Plus(source));
        all.push(Change::Measure(source));
        all.push(Change::ExtractRpu(source, true));
        all.push(Change::ExtractRpu(source, false));
        all.push(Change::ExtractHdr10Plus(source, true));
        all.push(Change::ExtractHdr10Plus(source, false));
        all.push(Change::ExtractOnlyFlac(source));
        all.push(Change::ExtractOnlyX265(source));
        all.push(Change::ExtractKeptFlac(source));
        all.push(Change::ExtractKeptX265(source));
    }

    all
}

/// A xorshift generator, so that the picked jobs are the same on each run
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// What validate and the plan make of one job
struct Verdict {
    /// The class of the job: validate's verdict and the writer
    class: String,
    /// The job is wrong: it panics, or validate passes it and it is not
    /// the muxer's
    wrong: bool,
}

/// The verdict of the job of `spec` over the sources of `probes`
fn verdict(spec: &RemuxSpec, probes: &[MediaInfo]) -> Verdict {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let validated = catch_unwind(AssertUnwindSafe(|| spec.validate(&context)));
    let fed = as_the_mux_feeds(spec, &context);
    let writer = match new_file_writer(spec, &fed.sources) {
        None => "none",
        Some(NewFileWriter::Muxer) => "muxer",
        Some(NewFileWriter::Refused(_)) => "refused",
    };

    match validated {
        Err(_) => Verdict {
            class: format!("validate panics, writer {writer}"),
            wrong: true,
        },
        Ok(Err(_)) => Verdict {
            class: format!("refused, writer {writer}"),
            wrong: false,
        },
        Ok(Ok(())) => {
            let new_file = matches!(spec.destination, Destination::NewFile { .. });
            let compiled = catch_unwind(AssertUnwindSafe(|| {
                let graph = compile(spec, &context, anchor(spec)).ok()?;
                let order = graph.order().ok()?;
                let muxed = (order.iter()).any(|&ix| matches!(&graph[ix].step, Step::Mux(_)));
                Some(muxed)
            }));
            let (plan, wrong) = match compiled {
                Err(_) => ("the plan panics", true),
                Ok(None) => ("no plan", true),
                Ok(Some(true)) => ("a mux", !new_file),
                Ok(Some(false)) => ("no mux", new_file),
            };
            Verdict {
                class: format!("passed, writer {writer}, {plan}"),
                wrong,
            }
        }
    }
}

/// The jobs and their verdicts, by class
#[derive(Default)]
struct Tally {
    jobs: u64,
    classes: BTreeMap<String, u64>,
    wrong: Vec<String>,
}

impl Tally {
    fn run(&mut self, label: String, spec: &RemuxSpec, probes: &[MediaInfo]) {
        let verdict = verdict(spec, probes);
        self.jobs += 1;
        *self.classes.entry(verdict.class.clone()).or_default() += 1;
        if verdict.wrong {
            self.wrong.push(format!("{label} => {}", verdict.class));
        }
    }
}

/// The job of `input` that keeps every track of each of `extras`, with the
/// name of each file
fn job_of(
    kinds: &[(String, MediaInfo)],
    input: usize,
    extras: &[usize],
) -> (RemuxSpec, Vec<MediaInfo>, String) {
    let (input_name, input) = &kinds[input];
    let mut probes = vec![input.clone()];
    let mut spec = RemuxSpec::keeping_all(input, "in", "out.mkv");
    if !input.attachments.is_empty() {
        spec.attachments = (input.attachments.iter())
            .map(|attachment| AttachmentSelection::Keep(attachment.id))
            .collect();
    }
    let mut names = vec![input_name.clone()];
    for (n, &extra) in extras.iter().enumerate() {
        let (name, probe) = &kinds[extra];
        if spec.add_extra(format!("extra{n}").into(), probe).is_some() {
            probes.push(probe.clone());
            names.push(name.clone());
        }
    }

    (spec, probes, names.join("+"))
}

/// The kinds of `kinds` that the extras of a job are of: a Matroska film,
/// a Matroska file with a track the probe cannot number and one whose
/// header does not read, an MP4 file, a file that ffmpeg's pipe carries, a
/// text file, a transport stream with a track the muxer does not take, and
/// a file of a format that no reader takes
fn extra_kinds(kinds: &[(String, MediaInfo)]) -> Vec<usize> {
    let named = |name: &str| (kinds.iter()).position(|(kind, _)| kind == name);
    let extras = [
        "mkv-plain",
        "mkv-last-unnumbered-0",
        "mkv-entries-unread",
        "mp4",
        "ac3-ac3",
        "srt-subrip",
        "ts-latm",
        "w64",
    ];

    extras.into_iter().filter_map(named).collect()
}

/// Runs each kind of `inputs` as the input, alone and beside each kind of
/// `extras` as an extra, and beside two kinds that `rng` picks, with each
/// change of the job alone, and with pairs and triples of changes that
/// `rng` picks
fn run_each_change(
    kinds: &[(String, MediaInfo)],
    inputs: &[usize],
    extras: &[usize],
    rng: &mut Rng,
) -> Tally {
    let mut tally = Tally::default();
    for &input in inputs {
        let mut sets: Vec<Vec<usize>> = vec![Vec::new()];
        sets.extend(extras.iter().map(|&extra| vec![extra]));
        for _ in 0..2 {
            sets.push(vec![rng.below(kinds.len()), rng.below(kinds.len())]);
        }

        for set in sets {
            let (spec, probes, names) = job_of(kinds, input, &set);
            let all = changes(probes.len());
            for (n, &change) in all.iter().enumerate() {
                let mut job = spec.clone();
                if apply(&mut job, &probes, change, n) {
                    tally.run(format!("{names} :: {change:?}"), &job, &probes);
                }
            }

            let combos = if set.is_empty() { 40 } else { 6 };
            for _ in 0..combos {
                let count = 2 + rng.below(2);
                let picked: Vec<Change> = (0..count).map(|_| all[rng.below(all.len())]).collect();
                let mut job = spec.clone();
                let mut applied = Vec::new();
                for (n, &change) in picked.iter().enumerate() {
                    if apply(&mut job, &probes, change, n) {
                        applied.push(format!("{change:?}"));
                    }
                }
                if applied.len() >= 2 {
                    let label = format!("{names} :: {}", applied.join(" , "));
                    tally.run(label, &job, &probes);
                }
            }
        }
    }

    tally
}

/// Fails on each wrong job that `tally` holds, and names forty of them
fn assert_none_wrong(tally: &Tally) {
    let shown: Vec<&String> = tally.wrong.iter().take(40).collect();
    assert!(
        tally.wrong.is_empty(),
        "{} of {} jobs, by class {:#?}: {shown:#?}",
        tally.wrong.len(),
        tally.jobs,
        tally.classes
    );
}

/// The kinds of `kinds` that are Matroska files, recorded or made
fn matroska_kinds(kinds: &[(String, MediaInfo)], recorded: bool) -> Vec<usize> {
    let matroska = |n: &usize| kinds[*n].1.container.is_matroska();
    let of_record = |n: &usize| kinds[*n].0.starts_with("mkv-recorded-") == recorded;

    (0..kinds.len())
        .filter(matroska)
        .filter(of_record)
        .collect()
}

/// A job of a recorded Matroska film that validate passes is the muxer's
#[test]
fn every_job_of_a_recorded_matroska_film_that_validate_passes_is_the_muxers() {
    let kinds = kinds();
    let inputs = matroska_kinds(&kinds, true);
    let extras = extra_kinds(&kinds);
    let tally = run_each_change(&kinds, &inputs, &extras, &mut Rng(0x9E37_79B9_7F4A_7C15));

    assert_none_wrong(&tally);
}

/// A job of a made Matroska file that validate passes is the muxer's: a
/// file with a track the probe cannot number, a track without a UID, a
/// header that does not read to its end, a WebM file
#[test]
fn every_job_of_a_made_matroska_file_that_validate_passes_is_the_muxers() {
    let kinds = kinds();
    let inputs = matroska_kinds(&kinds, false);
    let extras = extra_kinds(&kinds);
    let tally = run_each_change(&kinds, &inputs, &extras, &mut Rng(0x2545_F491_4F6C_DD1D));

    assert_none_wrong(&tally);
}

/// A job of a file of any other kind that validate passes is the muxer's,
/// alone, beside a Matroska film and beside a file of a format that no
/// reader takes
#[test]
fn every_job_of_a_file_of_another_kind_that_validate_passes_is_the_muxers() {
    let kinds = kinds();
    let inputs: Vec<usize> = (0..kinds.len())
        .filter(|&n| !kinds[n].1.container.is_matroska())
        .collect();
    let named = |name: &str| (kinds.iter()).position(|(kind, _)| kind == name);
    let extras: Vec<usize> = ["mkv-plain", "w64"].into_iter().filter_map(named).collect();
    let tally = run_each_change(&kinds, &inputs, &extras, &mut Rng(0x1234_5678_9ABC_DEF1));

    assert_none_wrong(&tally);
}

/// Each encode of a made Matroska file's track beside each other change
/// is the muxer's where validate passes it: a converted track, a bake, an
/// extraction of the encode, a track the muxer does not take
#[test]
fn every_encode_of_a_made_matroska_file_beside_another_change_is_the_muxers() {
    let kinds = kinds();
    let mut tally = Tally::default();
    for input in matroska_kinds(&kinds, false) {
        let (spec, probes, names) = job_of(&kinds, input, &[]);
        let all = changes(probes.len());
        let encodes = all.iter().filter(|change| change.encodes());
        for (n, &encode) in encodes.enumerate() {
            for &other in &all {
                let mut job = spec.clone();
                if apply(&mut job, &probes, encode, n) && apply(&mut job, &probes, other, 99) {
                    tally.run(format!("{names} :: {encode:?} , {other:?}"), &job, &probes);
                }
            }
        }
    }

    assert_none_wrong(&tally);
}
