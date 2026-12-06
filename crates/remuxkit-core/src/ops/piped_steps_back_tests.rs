//! A program stream whose clock steps back, taken through the probe, the
//! plan and the mux. The output starts where the earliest kept track of
//! sound or picture starts in the stream ffmpeg reads, with the steps back
//! written ahead. The probe reads the file as it is

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::MatroskaFile;

use super::graph::anchor;
use super::{Step, compile};
use crate::mux::Mux;
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, TrackKind};
use crate::spec::RemuxSpec;
use crate::testing::{self, plan_context, probed};

/// The ticks of 90 kHz of a millisecond
const TICKS_PER_MILLISECOND: u64 = 90;

/// The `stream_id` of a pack header, of the system header and of the
/// padding stream (ISO/IEC 13818-1, table 2-22)
const PACK: u8 = 0xBA;
const SYSTEM_HEADER: u8 = 0xBB;
const PADDING: u8 = 0xBE;

/// The `stream_id` of the fixture's picture
const PICTURE: u8 = 0xE0;

/// ffmpeg's stream counts in whole milliseconds
const PIPE_ROUNDS_BY: Duration = Duration::from_millis(1);

/// The checked-in program stream of a second of MPEG-2, AC-3 and MP2. Its
/// packs are MPEG-2's, and its PES headers too
pub(super) fn fixture() -> Vec<u8> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-pictures");

    std::fs::read(fixtures.join("program-stream.vob")).unwrap()
}

/// Adds `ticks` to the 33 bits of the time in the five bytes of `time`,
/// with its markers kept (ISO/IEC 13818-1, 2.4.3.7)
fn time_later(time: &mut [u8], ticks: u64) {
    let byte = |at: usize| u64::from(time[at]);
    let value = (byte(0) >> 1 & 0x07) << 30
        | (byte(1) << 7 | byte(2) >> 1) << 15
        | (byte(3) << 7 | byte(4) >> 1);
    let value = (value + ticks) % (1 << 33);
    time[0] = time[0] & 0xF1 | ((value >> 30 & 0x07) as u8) << 1;
    time[1] = (value >> 22) as u8;
    time[2] = ((value >> 15 & 0x7F) as u8) << 1 | 0x01;
    time[3] = (value >> 7) as u8;
    time[4] = ((value & 0x7F) as u8) << 1 | 0x01;
}

/// Adds `ticks` to the base of 33 bits of the SCR in the six bytes of `scr`,
/// with its markers and its extension kept (ISO/IEC 13818-1, 2.5.3.4)
fn scr_later(scr: &mut [u8], ticks: u64) {
    let byte = |at: usize| u64::from(scr[at]);
    let base = (byte(0) >> 3 & 0x07) << 30
        | (byte(0) & 0x03) << 28
        | byte(1) << 20
        | (byte(2) >> 3) << 15
        | (byte(2) & 0x03) << 13
        | byte(3) << 5
        | byte(4) >> 3;
    let base = (base + ticks) % (1 << 33);
    scr[0] = scr[0] & 0xC4 | ((base >> 30 & 0x07) as u8) << 3 | (base >> 28 & 0x03) as u8;
    scr[1] = (base >> 20) as u8;
    scr[2] = scr[2] & 0x04 | ((base >> 15 & 0x1F) as u8) << 3 | (base >> 13 & 0x03) as u8;
    scr[3] = (base >> 5) as u8;
    scr[4] = scr[4] & 0x07 | ((base & 0x1F) as u8) << 3;
}

/// `vob` as a DVD's cell `millis` into the clock: each SCR, PTS and DTS
/// later by that. Where `picture_alone`, each PES packet of another stream
/// is turned into padding. A pack header's stuffing length is the low three
/// bits of its 14th byte (2.5.3.3). A PES header's second flags byte starts
/// with PTS_DTS_flags, and the PTS and the DTS follow its length byte
/// (2.4.3.7)
pub(super) fn cell(vob: &[u8], millis: u64, picture_alone: bool) -> Vec<u8> {
    let ticks = millis * TICKS_PER_MILLISECOND;
    let mut out = vob.to_vec();
    let mut at = 0;
    while at + 4 <= out.len() {
        let id = out[at + 3];
        let length = match id {
            PACK => {
                scr_later(&mut out[at + 4..at + 10], ticks);
                14 + usize::from(out[at + 13] & 0x07)
            }
            0xB9 => 4,
            _ => 6 + usize::from(u16::from_be_bytes([out[at + 4], out[at + 5]])),
        };
        let timed = !matches!(id, PACK | 0xB9 | SYSTEM_HEADER | PADDING | 0xBF);
        if timed {
            let times = [0, 0, 1, 2][usize::from(out[at + 7] >> 6)];
            for nth in 0..times {
                time_later(&mut out[at + 9 + 5 * nth..at + 14 + 5 * nth], ticks);
            }

            if picture_alone && id != PICTURE {
                out[at + 3] = PADDING;
            }
        }

        at += length;
    }

    out
}

/// The tracks that a job keeps of its file
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    EveryTrack,
    SoundAlone,
}

/// The mux that the plan of the job that keeps `kept` of the file at
/// `input`, whose probe is `probe`, has. It writes its output beside the
/// file, named after it
fn planned(probe: &MediaInfo, input: &Path, kept: Kept) -> Mux {
    let output = input.with_extension("mkv");
    let mut spec = RemuxSpec::keeping_all(probe, input, output);
    if kept == Kept::SoundAlone {
        let sound = |id: u64| {
            let mut tracks = probe.selectable();
            tracks.any(|(kind, common)| kind == TrackKind::Audio && u64::from(common.index) == id)
        };
        spec.tracks.retain(|track| sound(track.id));
    }

    let context = PlanContext {
        sources: vec![probe.clone()],
        ..plan_context(probe)
    };
    let graph = compile(&spec, &context, anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// The times of the blocks of each track of the output of the plan that
/// keeps `kept` of the file `bytes`, written as `name` in `dir`, by the
/// TrackNumber
fn remuxed(dir: &Path, name: &str, bytes: &[u8], kept: Kept) -> Vec<Vec<Duration>> {
    let input: PathBuf = dir.join(name);
    std::fs::write(&input, bytes).unwrap();
    let mux = planned(&probed(&input), &input, kept);
    crate::mux::mux(
        &mux,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let mut file = MatroskaFile::open(std::fs::File::open(&mux.output).unwrap()).unwrap();
    let mut tracks = vec![Vec::new(); 3];
    while let Some((number, packet)) = file.next_packet().unwrap() {
        tracks[number as usize - 1].push(packet.time);
    }

    tracks
}

/// A cell of the fixture's picture alone 20 s into the clock, then a cell
/// of the whole fixture 3 s into it. The sound first appears after the
/// step back, at a clock 17 s below the picture's. The probe's start of the
/// sound lies 17 s below the picture's, and ffmpeg's stream has it 10 s
/// and more after the picture's end. So the output starts with the
/// picture, at 0. The second cell keeps the sync between its tracks that
/// the fixture has
#[test]
fn a_sound_that_first_appears_after_a_step_back_to_a_lower_clock_starts_where_ffmpegs_stream_has_it()
 {
    let dir = tempfile::tempdir().unwrap();
    let vob = fixture();
    let every = Kept::EveryTrack;
    let alone = remuxed(dir.path(), "alone.vob", &cell(&vob, 3000, false), every);
    let joined = [cell(&vob, 20_000, true), cell(&vob, 3000, false)].concat();

    let tracks = remuxed(dir.path(), "joined.vob", &joined, every);

    let first = |blocks: &[Duration]| blocks.iter().min().unwrap().as_nanos() as i128;
    // the picture's blocks of the first cell, then of the second
    let (picture_before, picture_after) = tracks[0].split_at(alone[0].len());
    assert_eq!(first(picture_before), 0);
    for sound in [1, 2] {
        let sync = first(&tracks[sound]) - first(picture_after);
        let sync_alone = first(&alone[sound]) - first(&alone[0]);
        let off = (sync - sync_alone).unsigned_abs();
        assert!(
            off <= PIPE_ROUNDS_BY.as_nanos(),
            "track {sound}: {sync} for {sync_alone}"
        );
    }
}

/// A cell of the fixture's picture alone 200 s into the clock, then a cell
/// of the whole fixture 3 s into it, in a job that keeps the sound alone.
/// The sound first appears after the step back, more than 60 s below the
/// file's first time. libavformat takes such a time a period of the clock
/// later, and the probe has the sound's start so. ffmpeg's stream has the
/// sound after the picture's end, as the step back was written ahead. So
/// the output starts with the sound, as the output of the second cell
/// alone does
#[test]
fn a_sound_kept_alone_that_first_appears_after_a_step_back_of_more_than_60_s_starts_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let vob = fixture();
    let sound = Kept::SoundAlone;
    let alone = remuxed(dir.path(), "alone.vob", &cell(&vob, 3000, false), sound);
    let joined = [cell(&vob, 200_000, true), cell(&vob, 3000, false)].concat();

    let tracks = remuxed(dir.path(), "joined.vob", &joined, sound);

    let earliest = tracks.iter().flatten().min();
    assert_eq!(earliest, Some(&Duration::ZERO));
    assert_eq!(tracks, alone);
}
