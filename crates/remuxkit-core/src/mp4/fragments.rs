use std::collections::HashMap;

use super::Mp4Error;
use super::boxes::{BoxPath, Container, Fields};
use super::clock::NANOS_PER_SECOND;
use super::movie::{Refusal, Track};
use super::sample_tables::{RunSample, RunSamples};

/// The flags of a `tfhd` that say which of its fields it holds, and where
/// its runs' bytes are counted from (ISO/IEC 14496-12, 8.8.7)
const BASE_DATA_OFFSET: u32 = 0x1;
const SAMPLE_DESCRIPTION_INDEX: u32 = 0x2;
const DEFAULT_SAMPLE_DURATION: u32 = 0x8;
const DEFAULT_SAMPLE_SIZE: u32 = 0x10;
const DEFAULT_SAMPLE_FLAGS: u32 = 0x20;
const DEFAULT_BASE_IS_MOOF: u32 = 0x2_0000;

/// The flags of a `trun` that say which fields it and each of its samples
/// hold (ISO/IEC 14496-12, 8.8.8)
const DATA_OFFSET: u32 = 0x1;
const FIRST_SAMPLE_FLAGS: u32 = 0x4;
const SAMPLE_DURATION: u32 = 0x100;
const SAMPLE_SIZE: u32 = 0x200;
const SAMPLE_FLAGS: u32 = 0x400;
const SAMPLE_COMPOSITION_OFFSET: u32 = 0x800;

/// A sample's flags say it is no sync sample
const NOT_A_SYNC_SAMPLE: u32 = 0x1_0000;

/// What a `trex` gives the samples of a track's fragments, where neither
/// the `tfhd` nor the `trun` states a value
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct FragmentDefaults {
    description: u32,
    duration: u32,
    size: u32,
    flags: u32,
}

/// The defaults of each track, by its track_ID, from the `trex` boxes of
/// `mvex`, the body of an `mvex`
pub(super) fn parse_mvex(
    mvex: &[u8],
    path: &BoxPath,
) -> Result<HashMap<u32, FragmentDefaults>, Mp4Error> {
    let mut defaults = HashMap::new();
    let boxes = Container::read(mvex, path)?;
    for (n, body) in boxes.all(b"trex").enumerate() {
        let path = path.nth_child(b"trex", n + 1);
        let mut trex = Fields::new(body, &path);
        trex.version_and_flags()?;
        let track_id = trex.u32()?;
        let of_track = FragmentDefaults {
            description: trex.u32()?,
            duration: trex.u32()?,
            size: trex.u32()?,
            flags: trex.u32()?,
        };
        defaults.insert(track_id, of_track);
    }

    Ok(defaults)
}

/// Whether a video sample of `flags` is a sync sample: one that says
/// neither that it is none nor that it depends on another
/// (`r_qtmp4.cpp:892`; `mov.c:6058-6060`)
fn is_sync(flags: u32) -> bool {
    let depends_on_another = flags >> 24 & 3 == 1;

    flags & NOT_A_SYNC_SAMPLE == 0 && !depends_on_another
}

/// One run of a `traf`: where its bytes start in the file, and its samples
struct Run {
    offset: u64,
    samples: RunSamples,
}

impl Run {
    /// Where the run's bytes end in the file
    fn ends(&self) -> u64 {
        self.offset.saturating_add(self.samples.bytes())
    }

    /// Whether the run's samples state no field and have no bytes. Such
    /// samples last their durations and make no sample of the track
    fn is_time_alone(&self) -> bool {
        matches!(self.samples, RunSamples::Alike { sample, .. } if sample.size == 0)
    }
}

/// Where a `trun`'s bytes may lie
struct Room {
    /// Where a run without a data offset is counted from, and where one
    /// without follows the run before
    base: u64,
    follows: u64,
    /// The bytes of the file that samples without a field of their own may
    /// still name, and the file's length
    unnamed: u64,
    file_length: u64,
    /// The track is no video track. mkvmerge takes each of its samples for
    /// a sync sample, whatever its flags say (`r_qtmp4.cpp:892`). ffmpeg
    /// reads the flags of any track, and calls a file broken whose audio
    /// has no keyframe
    every_sample_syncs: bool,
}

/// The `trun` of `body`, whose bytes start at the base of `room` plus its
/// own data offset, or without one where the run before it ended. A sample
/// takes of `defaults` what the run does not state for it.
///
/// A run that states no field of its samples holds no more of them than
/// fit in what `room` leaves: their count is bounded by nothing else
fn parse_trun(
    body: &[u8],
    path: &BoxPath,
    room: &Room,
    defaults: FragmentDefaults,
) -> Result<Run, Mp4Error> {
    let mut trun = Fields::new(body, path);
    let (_, flags) = trun.version_and_flags()?;
    let count = trun.u32()?;
    let offset = match flags & DATA_OFFSET != 0 {
        // signed, and counted from the base
        true => room.base.checked_add_signed(trun.i32()?.into()),
        false => Some(room.follows),
    };
    let offset = offset.ok_or_else(|| path.malformed("its data starts before the file"))?;
    let first_flags = match flags & FIRST_SAMPLE_FLAGS != 0 {
        true => Some(trun.u32()?),
        false => None,
    };

    let states = |field: u32| flags & field != 0;
    let syncs = |flags: u32| room.every_sample_syncs || is_sync(flags);
    let fields = [
        SAMPLE_DURATION,
        SAMPLE_SIZE,
        SAMPLE_FLAGS,
        SAMPLE_COMPOSITION_OFFSET,
    ];
    let width = 4 * fields.iter().filter(|field| states(**field)).count();
    if width == 0 {
        let sample = RunSample {
            duration: defaults.duration,
            size: defaults.size,
            composition_offset: 0,
            sync: syncs(defaults.flags),
        };
        let fit = match defaults.size {
            // samples of no bytes last their durations alone
            0 => u64::from(count),
            size => (room.file_length.saturating_sub(offset)).min(room.unnamed) / u64::from(size),
        };
        let samples = RunSamples::Alike {
            count: count.min(u32::try_from(fit).unwrap_or(u32::MAX)),
            sample,
            first_is_sync: first_flags.map_or(sample.sync, syncs),
        };

        return Ok(Run { offset, samples });
    }

    let mut entries = Fields::new(trun.entries(count, width)?, path);
    let mut samples = Vec::with_capacity(count as usize);
    for number in 0..count {
        let mut field = |stated: u32, default: u32| match states(stated) {
            true => entries.u32(),
            false => Ok(default),
        };
        let duration = field(SAMPLE_DURATION, defaults.duration)?;
        let size = field(SAMPLE_SIZE, defaults.size)?;
        // the first sample's own flags stand over the run's for it, as
        // mkvmerge and ffmpeg read a run that states both
        // (`r_qtmp4.cpp:890`; `mov.c:6028-6036`)
        let of_the_run = first_flags
            .filter(|_| number == 0)
            .unwrap_or(defaults.flags);
        let sample_flags = field(SAMPLE_FLAGS, of_the_run)?;
        // signed in either version, as mkvmerge and ffmpeg read it
        // (`r_qtmp4.cpp:897`; `mov.c:6037-6039`)
        let composition_offset = field(SAMPLE_COMPOSITION_OFFSET, 0)? as i32;
        samples.push(RunSample {
            duration,
            size,
            composition_offset,
            sync: syncs(sample_flags),
        });
    }

    Ok(Run {
        offset,
        samples: RunSamples::Listed(samples),
    })
}

/// One `traf` as its boxes read
struct TrackFragment {
    track_id: u32,
    /// The sample description its samples use
    description: u32,
    /// From `tfdt`
    decode_time: Option<u64>,
    runs: Vec<Run>,
}

/// Adds the samples of one fragment to the tracks of `tracks` that they
/// belong to. `moof` is the body of the fragment's `moof`, which starts at
/// byte `moof_at` of a file of `file_length` bytes. `defaults` holds each
/// track's `trex`. A `moof` that does not read adds nothing.
///
/// A run's bytes start at the `tfhd`'s base data offset. Without one they
/// start at the `moof`'s start, where the `tfhd` says so or the `traf` is
/// the `moof`'s first, and else where the `traf` before ended
/// (`r_qtmp4.cpp:831-833`; `mov.c:5715-5717`). The `trun`'s own offset is
/// added to that. A `trun` without one follows the run before it
/// (ISO/IEC 14496-12, 8.8.8), where mkvmerge and ffmpeg start it at the
/// base again.
///
/// The first sample decodes at the `tfdt`, and without one where the
/// track's samples so far end (`mov.c:5941-5952`). mkvmerge reads no
/// `tfdt`. A run of samples that have no bytes and state no field adds no
/// sample, and the next run decodes after its durations.
///
/// A track is refused when a `tfdt` lies before that end, when a fragment
/// uses another sample description than the first, when its own tables
/// disagree, when its times pass what the reader counts, and when its
/// samples pass what the reader holds. A `traf` of a track the file does
/// not have is passed over
pub(super) fn add_fragment(
    tracks: &mut [Track],
    defaults: &HashMap<u32, FragmentDefaults>,
    moof_at: u64,
    moof: &[u8],
    file_length: u64,
) -> Result<(), Mp4Error> {
    let path = BoxPath::top(b"moof");
    let boxes = Container::read(moof, &path)?;
    let mut fragments = Vec::new();
    // the bytes that samples without a field of their own name, by track
    let mut named: HashMap<u32, u64> = HashMap::new();
    let mut traf_before_ended = moof_at;
    for (n, body) in boxes.all(b"traf").enumerate() {
        let path = path.nth_child(b"traf", n + 1);
        let traf = Container::read(body, &path)?;
        let tfhd_path = path.child(b"tfhd");
        let mut tfhd = Fields::new(traf.required(b"tfhd")?, &tfhd_path);
        let (_, flags) = tfhd.version_and_flags()?;
        let track_id = tfhd.u32()?;
        let mut of_track = defaults.get(&track_id).copied().unwrap_or_default();
        let base = match flags & BASE_DATA_OFFSET != 0 {
            true => tfhd.u64()?,
            false if flags & DEFAULT_BASE_IS_MOOF != 0 || n == 0 => moof_at,
            false => traf_before_ended,
        };
        let stated: [(u32, &mut u32); 4] = [
            (SAMPLE_DESCRIPTION_INDEX, &mut of_track.description),
            (DEFAULT_SAMPLE_DURATION, &mut of_track.duration),
            (DEFAULT_SAMPLE_SIZE, &mut of_track.size),
            (DEFAULT_SAMPLE_FLAGS, &mut of_track.flags),
        ];
        for (field, value) in stated {
            if flags & field != 0 {
                *value = tfhd.u32()?;
            }
        }

        let decode_time = match traf.first(b"tfdt") {
            Some(body) => {
                let path = path.child(b"tfdt");
                let mut tfdt = Fields::new(body, &path);
                let (version, _) = tfdt.version_and_flags()?;
                Some(tfdt.u32_or_u64(version)?)
            }
            None => None,
        };

        let of_this_id = |track: &&Track| track.header.track_id == track_id;
        let track = tracks.iter().find(of_this_id);
        let in_tables = track.map_or(0, |track| track.tables.alike_bytes());
        let every_sample_syncs = track.is_some_and(|track| &track.handler.0 != b"vide");
        let named = named.entry(track_id).or_insert(in_tables);
        let mut runs: Vec<Run> = Vec::new();
        for (n, body) in traf.all(b"trun").enumerate() {
            let path = path.nth_child(b"trun", n + 1);
            let room = Room {
                base,
                follows: runs.last().map_or(base, Run::ends),
                unnamed: file_length.saturating_sub(*named),
                file_length,
                every_sample_syncs,
            };
            let run = parse_trun(body, &path, &room, of_track)?;
            if let RunSamples::Alike { .. } = run.samples {
                *named = named.saturating_add(run.samples.bytes());
            }

            runs.push(run);
        }

        traf_before_ended = runs.last().map_or(traf_before_ended, Run::ends);
        fragments.push(TrackFragment {
            track_id,
            description: of_track.description,
            decode_time,
            runs,
        });
    }

    for fragment in &fragments {
        let of_this_id = |track: &&mut Track| track.header.track_id == fragment.track_id;
        if let Some(track) = tracks.iter_mut().find(of_this_id) {
            add_track_fragment(track, fragment);
        }
    }

    Ok(())
}

/// Adds the samples of `fragment` to `track`, its track, or refuses the
/// track. A track that is refused already takes none, and a `traf` without
/// a sample changes nothing
fn add_track_fragment(track: &mut Track, fragment: &TrackFragment) {
    let no_sample = (fragment.runs.iter()).all(|run| run.samples.count() == 0);
    if track.refusal.is_some() || no_sample {
        return;
    }

    let ends = track.tables.decode_end();
    let starts = fragment.decode_time.unwrap_or(ends);
    let lasts = (fragment.runs.iter())
        .map(|run| run.samples.duration())
        .fold(0, u64::saturating_add);
    // a time in nanoseconds takes 63 bits
    let last_nanos = u128::from(starts.saturating_add(lasts)) * u128::from(NANOS_PER_SECOND)
        / u128::from(track.media.timescale.max(1));
    // a reader of one description takes 0 as the first
    track.refusal = if track.tables.mismatch().is_some() {
        Some(Refusal::FragmentsAfterMismatch)
    } else if fragment.description.max(1) != track.description {
        Some(Refusal::FragmentDescription(fragment.description))
    } else if starts < ends {
        Some(Refusal::FragmentOverlap)
    } else if last_nanos > i64::MAX as u128 {
        Some(Refusal::FragmentTime)
    } else {
        None
    };
    if track.refusal.is_some() {
        return;
    }

    let mut decode_time = starts;
    for run in &fragment.runs {
        if run.is_time_alone() {
            decode_time = decode_time.saturating_add(run.samples.duration());
            continue;
        }

        if run.samples.count() == 0 {
            continue;
        }

        if !(track.tables).add_run(run.offset, decode_time, &run.samples) {
            track.refusal = Some(Refusal::FragmentsTooLarge);
            return;
        }

        decode_time = track.tables.decode_end();
    }

    track.tables.decode_from(decode_time);
}
